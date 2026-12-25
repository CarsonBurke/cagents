//! Merging a pull request: whether GitHub lets the signed-in account, what
//! stands against it, and the merge itself, of the commit the person was
//! shown.
//!
//! What stands against it, such as a review that asks for changes, is for the
//! person to weigh: they may merge anyway. What holds it back can't be passed
//! over here. Only the daemon can merge, for the person or for an agent with
//! Full approvals by the same rules, so the part that does is not in any other
//! program.

use super::*;
use crate::work::{CheckOutcome, CheckState, Read};

#[cfg(feature = "host")]
mod acting;
mod ai_credit;

pub use ai_credit::put_back;

/// How a merge lands a pull request's commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

impl MergeMethod {
    fn from_github(value: &str) -> Option<Self> {
        match value {
            "MERGE" => Some(Self::Merge),
            "SQUASH" => Some(Self::Squash),
            "REBASE" => Some(Self::Rebase),
            _ => None,
        }
    }

    /// Whether it makes a commit of its own, which says something.
    pub fn makes_a_commit(self) -> bool {
        self != Self::Rebase
    }

    /// What doing it is called.
    pub fn verb(self) -> &'static str {
        match self {
            Self::Merge => "Merge",
            Self::Squash => "Squash and merge",
            Self::Rebase => "Rebase and merge",
        }
    }
}

/// What the commit a merge makes says.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeMessage {
    pub title: String,
    pub body: String,
}

/// Something that speaks against merging, which the person may do anyway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Against {
    /// A review that asks for changes and still stands.
    Objection(Objection),
    /// A check that didn't pass, by name.
    FailedCheck(String),
    /// A check that hasn't finished, by name.
    RunningCheck(String),
    /// GitHub says not every check passed, and not which.
    Checks,
    /// GitHub lists no checks, and it changed so lately that some may start.
    ChecksMayStart,
    /// Not every check passed, and this many beside the ones named were not
    /// read.
    UnlistedChecks(u64),
    /// It is at this commit now, and not at the one the person was looking at
    /// when they asked to merge it.
    NewCommits(String),
}

impl Against {
    /// Whether it is what `other` said, though commits may have come since.
    fn is(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Objection(this), Self::Objection(other)) => this.review == other.review,
            (Self::UnlistedChecks(_), Self::UnlistedChecks(_)) => true,
            _ => self == other,
        }
    }
}

/// Which of `against` the person was not shown in `shown`.
pub fn unseen(against: &[Against], shown: &[Against]) -> Vec<Against> {
    against
        .iter()
        .filter(|against| !shown.iter().any(|shown| against.is(shown)))
        .cloned()
        .collect()
}

/// What stands against a merge, a line for each thing.
pub fn said(against: &[Against]) -> Vec<String> {
    let mut lines: Vec<String> = against
        .iter()
        .filter_map(|against| match against {
            Against::NewCommits(_) => {
                Some("It has new commits, which weren't there when you opened it".into())
            }
            Against::Objection(objection) => {
                Some(asked_for_changes(std::slice::from_ref(objection)))
            }
            _ => None,
        })
        .collect();
    let named = |pick: fn(&Against) -> Option<&String>| -> Vec<&str> {
        against
            .iter()
            .filter_map(pick)
            .map(String::as_str)
            .collect()
    };
    let failed = named(|against| match against {
        Against::FailedCheck(name) => Some(name),
        _ => None,
    });
    let running = named(|against| match against {
        Against::RunningCheck(name) => Some(name),
        _ => None,
    });
    match failed.len() {
        0 => {}
        1 => lines.push(format!("1 check didn't pass: {}", failed[0])),
        count => lines.push(format!("{count} checks didn't pass: {}", listed(&failed))),
    }
    match running.len() {
        0 => {}
        1 => lines.push(format!("1 check is still running: {}", running[0])),
        count => lines.push(format!(
            "{count} checks are still running: {}",
            listed(&running)
        )),
    }
    if against.contains(&Against::Checks) {
        lines.push("Not every check has passed".into());
    }
    if against.contains(&Against::ChecksMayStart) {
        lines.push("It changed a few minutes ago, so checks may still start".into());
    }
    for against in against {
        match against {
            Against::UnlistedChecks(1) => {
                lines.push("1 check wasn't read, and may have failed".into());
            }
            Against::UnlistedChecks(count) => {
                lines.push(format!("{count} checks weren't read, and may have failed"));
            }
            _ => {}
        }
    }
    lines
}

/// The first few of `names`, and how many more there are.
fn listed(names: &[&str]) -> String {
    const SHOWN: usize = 3;
    let shown = names[..names.len().min(SHOWN)].join(", ");
    match names.len().saturating_sub(SHOWN) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

/// Why a pull request can't be merged from here now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Held {
    Merged,
    Closed,
    Draft,
    /// The signed-in account may not merge in `repository`.
    NotPermitted {
        repository: String,
    },
    /// The repository allows no way of merging this knows.
    NoMethod {
        repository: String,
    },
    /// Not every review could be read, so one may ask for changes.
    ReviewsUnread,
    /// GitHub's answer says nothing of its checks, so one may have failed.
    ChecksUnread,
    Conflicts,
    /// The base's rules ask for a branch that has its latest commits.
    Behind,
    /// The base's rules hold it back.
    Blocked,
    /// GitHub is still working out whether it can be merged.
    Settling,
}

impl Held {
    /// Why, and what to do about it. `base` is the branch it goes into.
    pub fn reason(&self, base: &str) -> String {
        match self {
            Self::Merged => "It's already merged.".into(),
            Self::Closed => "It's closed. Reopen it on GitHub to merge it.".into(),
            Self::Draft => {
                "It's a draft. Mark it ready for review on GitHub to merge it.".into()
            }
            Self::NotPermitted { repository } => format!(
                "Your GitHub account can't merge in {repository}. Ask someone who can."
            ),
            Self::NoMethod { repository } => format!(
                "{repository} allows no way of merging that cagents knows. Merge it on GitHub."
            ),
            Self::ReviewsUnread => "Its reviews couldn't all be read, so one may ask for changes. Try again, or merge it on GitHub.".into(),
            Self::ChecksUnread => "Its checks couldn't be read, so one may have failed. Try again, or merge it on GitHub.".into(),
            Self::Conflicts => {
                format!("It conflicts with {base}. Resolve that on its branch first.")
            }
            Self::Behind => format!(
                "{base} takes only branches that have its latest commits. Update this one first."
            ),
            Self::Blocked => format!(
                "The rules of {base} hold it back. GitHub shows what is missing."
            ),
            Self::Settling => {
                "GitHub is still working out whether it can be merged. Try again in a moment.".into()
            }
        }
    }
}

/// Where an open pull request stands with being merged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Standing {
    /// The commit all of this is about.
    pub head: String,
    /// The branch it goes into.
    pub base: String,
    /// The ways the repository allows, the one GitHub offers first in front.
    pub methods: Vec<MergeMethod>,
    pub against: Vec<Against>,
    pub held: Option<Held>,
    /// Whether nothing checks it: GitHub lists no checks, and none are to be
    /// expected any more.
    #[serde(default)]
    pub without_checks: bool,
    /// The checks that didn't pass, with their results and links, where this
    /// was read. Another program is told only their names, in `against`.
    #[serde(skip)]
    pub failed: Vec<PullRequestCheck>,
}

/// The fragments [`Standing::read`] needs: `MergesWith` on the repository, and
/// `Mergeable` on its `pullRequest`.
pub(super) fn fragments() -> String {
    format!(
        "fragment MergesWith on Repository{{viewerPermission viewerDefaultMergeMethod mergeCommitAllowed squashMergeAllowed rebaseMergeAllowed}} fragment Mergeable on PullRequest{{mergeStateStatus {}}}",
        authored::CHECKS
    )
}

impl Standing {
    /// Reads it from a `repository` whose `pullRequest` was asked for its
    /// state, head and base too, with the reviews that ask for changes, `None`
    /// where they couldn't all be read, at `now_unix_ms`. `None` when the
    /// answer lacks any of it.
    pub(super) fn read(
        repository: &serde_json::Value,
        key: &GitHubRepoKey,
        objections: Option<&[Objection]>,
        now_unix_ms: u64,
    ) -> Option<Self> {
        let pull_request = repository.get("pullRequest")?;
        let text = |name: &str| pull_request.get(name)?.as_str();
        let offered = repository.get("viewerDefaultMergeMethod")?.as_str()?;
        let mut methods: Vec<MergeMethod> = [
            (MergeMethod::Squash, "squashMergeAllowed"),
            (MergeMethod::Merge, "mergeCommitAllowed"),
            (MergeMethod::Rebase, "rebaseMergeAllowed"),
        ]
        .into_iter()
        .filter(|(_, allowed)| repository[allowed] == true)
        .map(|(method, _)| method)
        .collect();
        // `false` sorts first.
        methods.sort_by_key(|method| Some(*method) != MergeMethod::from_github(offered));
        let status = text("mergeStateStatus")?;
        let permission = repository
            .get("viewerPermission")?
            .as_str()
            .unwrap_or_default();
        let name = || format!("{}/{}", key.owner, key.name);

        let mut against: Vec<Against> = objections
            .unwrap_or_default()
            .iter()
            .cloned()
            .map(Against::Objection)
            .collect();
        let checks = unpassed(pull_request);
        let checks_unread = checks.is_none();
        let (checks, failed) = checks.unwrap_or_default();
        let lists_none = pull_request
            .pointer("/commits/nodes/0/commit/statusCheckRollup")
            .is_some_and(serde_json::Value::is_null);
        let updated = text("updatedAt").and_then(crate::work::github_time_unix_ms);
        let may_start = lists_none && crate::work::checks_may_start(updated, now_unix_ms);
        if may_start {
            against.push(Against::ChecksMayStart);
        } else if checks.is_empty() && status == "UNSTABLE" && !passed_when_run_again(pull_request)
        {
            against.push(Against::Checks);
        }
        against.extend(checks);

        let held = match text("state")? {
            "OPEN" => None,
            "MERGED" => Some(Held::Merged),
            _ => Some(Held::Closed),
        }
        .or_else(|| (pull_request["isDraft"] == true || status == "DRAFT").then_some(Held::Draft))
        .or_else(|| {
            (!matches!(permission, "WRITE" | "MAINTAIN" | "ADMIN"))
                .then(|| Held::NotPermitted { repository: name() })
        })
        .or_else(|| {
            methods
                .is_empty()
                .then(|| Held::NoMethod { repository: name() })
        })
        .or_else(|| objections.is_none().then_some(Held::ReviewsUnread))
        .or_else(|| checks_unread.then_some(Held::ChecksUnread))
        .or(match status {
            "CLEAN" | "HAS_HOOKS" | "UNSTABLE" => None,
            "DIRTY" => Some(Held::Conflicts),
            "BEHIND" => Some(Held::Behind),
            // An administrator could pass these over, which is theirs to do on
            // GitHub, where the rules are.
            "BLOCKED" => Some(Held::Blocked),
            _ => Some(Held::Settling),
        });
        Some(Self {
            head: text("headRefOid")?.to_owned(),
            base: text("baseRefName")?.to_owned(),
            methods,
            against,
            held,
            without_checks: lists_none && !may_start && status != "UNSTABLE",
            failed,
        })
    }
}

/// The checks of a pull request's head that haven't passed, each by its last
/// run for each event, as they stand against merging, and the failed runs as
/// GitHub has them. One GitHub's own verdict passes over, such as an earlier
/// run of a check since repeated, doesn't count. `None` when the answer lacks
/// the checks or their verdict, which is not the same as having none.
fn unpassed(pull_request: &serde_json::Value) -> Option<(Vec<Against>, Vec<PullRequestCheck>)> {
    if pull_request
        .pointer("/commits/nodes/0/commit/statusCheckRollup")?
        .is_null()
    {
        return Some(Default::default());
    }
    let mut row = pull_request.clone();
    authored::list_checks(&mut row);
    if row["statusCheckState"].as_str()? == "SUCCESS" {
        return Some(Default::default());
    }
    let listed = row["statusCheckRollup"].as_array().map_or(0, Vec::len);
    let unlisted = row["statusCheckCount"]
        .as_u64()
        .unwrap_or_default()
        .saturating_sub(u64::try_from(listed).unwrap_or(u64::MAX));
    let link = row["url"]
        .as_str()
        .and_then(|url| Url::parse(url).ok())
        .unwrap_or_else(|| Url::parse("https://github.com").expect("an address"));
    let checks = decode_value::<Vec<PullRequestCheckRollup>>(&row["statusCheckRollup"])
        .unwrap_or_default()
        .iter()
        .map(|check| check.summary(&link))
        .collect();
    // GitHub writes every time in UTC, so their text orders them.
    let last =
        PullRequestCheck::newest_runs(without_replaced(checks), |check| check.started_at.clone());
    let mut against: Vec<Against> = Vec::new();
    let mut failed = Vec::new();
    for check in last {
        let unpassed = match check.work_state() {
            Some(CheckState::Failed | CheckState::Cancelled) => {
                let name = check.name.clone();
                failed.push(check);
                Against::FailedCheck(name)
            }
            Some(CheckState::Pending) => Against::RunningCheck(check.name),
            _ => continue,
        };
        // Two workflows can have a check of the same name, and one can run it
        // for two events.
        if !against.contains(&unpassed) {
            against.push(unpassed);
        }
    }
    if unlisted > 0 {
        against.push(Against::UnlistedChecks(unlisted));
    } else if against.is_empty() && !passed_when_run_again(pull_request) {
        against.push(Against::Checks);
    }
    Some((against, failed))
}

/// Whether GitHub calls the checks failed only over cancelled ones that later
/// runs replaced, so that its row shows they passed.
fn passed_when_run_again(pull_request: &serde_json::Value) -> bool {
    let mut row = pull_request.clone();
    authored::list_checks(&mut row);
    row["statusCheckState"] == "FAILURE"
        && decode_value::<PullRequest>(&row)
            .is_ok_and(|row| row.check_outcome() == Some(CheckOutcome::Passing))
}

/// A pull request the person pressed Merge on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asked {
    pub pull_request: PullRequestKey,
    /// The commit of it they were looking at, where that is known. Commits
    /// that came since stand against the merge.
    pub shown: Option<String>,
}

/// What the person's window asks the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Request {
    /// What merging it would do, and whether anything is in the way.
    Ask(Asked),
    Merge(Box<Confirmed>),
}

/// A merge as the person confirmed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Confirmed {
    pub pull_request: PullRequestKey,
    /// The commit they were shown. No other is merged.
    pub head: String,
    /// The branch they were told it goes into.
    pub base: String,
    pub method: MergeMethod,
    /// What its commit says, word for word. `None` when it makes none.
    pub message: Option<MergeMessage>,
    /// What they were told stands against it, and chose to merge despite.
    /// Anything else that does by now stops it.
    pub despite: Vec<Against>,
}

/// What the person is asked before a merge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    pub pull_request: PullRequest,
    pub read: Option<Read>,
    pub standing: Standing,
    /// What GitHub would have the commit say, without lines that credit an
    /// AI. `None` when it is held back or makes no commit.
    pub message: Option<MergeMessage>,
    /// Those lines, each once.
    pub left_out: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    Question(Box<Question>),
    Merged {
        pull_request: Box<PullRequest>,
        read: Option<Read>,
    },
    /// Why there is no question to ask, or why it wasn't merged.
    Failed(String),
    /// The merge was sent, and why it isn't known what became of it: it may
    /// have merged. Ask again before another is sent.
    Unknown(String),
}

/// How long after it was asked for a merge may still be sent. One that GitHub
/// kept waiting longer is given up, so none lands after the window that asked
/// has stopped waiting.
pub const SEND_WITHIN: Duration = Duration::from_secs(60);
/// How long GitHub may take to answer the merge itself.
const MERGE_WITHIN: Duration = Duration::from_secs(60);
/// How long the window waits for the daemon's answer: until the last moment a
/// merge may be sent, its own bound, and time for the answer to arrive.
pub const DEADLINE: Duration =
    Duration::from_secs(SEND_WITHIN.as_secs() + MERGE_WITHIN.as_secs() + 30);

#[cfg(test)]
mod tests;

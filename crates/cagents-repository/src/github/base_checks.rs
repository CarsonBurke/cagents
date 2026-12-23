//! How a check fares without a pull request's changes: on the branch it goes
//! into and on the commit it began from. A check that fails there too is not
//! the pull request's to fix.

use super::{authored::context, *};
use crate::work::CheckState;

/// How far back on the base branch a finished run is looked for. Runs of a
/// busy branch are cancelled by the next landing, so its tip rarely has one.
const COMMITS: usize = 20;
const QUERY: &str = concat!(
    "query CagentsBaseChecks($owner:String!,$name:String!,$number:Int!,$base:String!,$commits:Int!){repository(owner:$owner,name:$name){ref(qualifiedName:$base){target{...on Commit{history(first:$commits){nodes{...Checked}}}}} pullRequest(number:$number){commits(first:1){nodes{commit{parents(first:1){nodes{...Checked}}}}}}}} fragment Checked on Commit{statusCheckRollup{contexts(first:100){totalCount pageInfo{hasNextPage endCursor} nodes{",
    context!(),
    "}}}}"
);

/// How a check fares without the pull request's changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnBase {
    Passes,
    Fails,
    /// It has not finished there, as one that runs only on pull requests.
    Never,
    /// GitHub did not list every check, and not this one.
    Unknown,
}

/// The checks of the base branch's last commits, newest first, and of the
/// commit a pull request began from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BaseChecks {
    branch: Vec<Commit>,
    began_at: Option<Commit>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Commit {
    checks: Vec<PullRequestCheck>,
    /// GitHub has more than it listed.
    is_cut: bool,
}

impl BaseChecks {
    /// How the check `name` of `workflow` fares there. Its newest finished
    /// run on the branch says; only without one does the commit the pull
    /// request began from, which the branch may have been repaired since.
    pub fn of(&self, workflow: &str, name: &str) -> OnBase {
        let mut is_cut = false;
        for commit in self.branch.iter().chain(&self.began_at) {
            match newest(&commit.checks, workflow, name).and_then(PullRequestCheck::work_state) {
                Some(CheckState::Passed) => return OnBase::Passes,
                Some(CheckState::Failed) => return OnBase::Fails,
                // Cancelled, skipped or not finished says nothing of it.
                _ => is_cut |= commit.is_cut,
            }
        }
        if is_cut {
            OnBase::Unknown
        } else {
            OnBase::Never
        }
    }
}

/// The last started of the runs of a check at one commit that finished with
/// a verdict. A status without a workflow is matched by its name alone.
fn newest<'a>(
    checks: &'a [PullRequestCheck],
    workflow: &str,
    name: &str,
) -> Option<&'a PullRequestCheck> {
    checks
        .iter()
        .filter(|check| {
            check.name == name
                && (check.workflow == workflow || check.workflow.is_empty() || workflow.is_empty())
                && matches!(
                    check.work_state(),
                    Some(CheckState::Passed | CheckState::Failed)
                )
        })
        // GitHub writes every time in UTC, so their text orders them.
        .max_by(|a, b| a.started_at.cmp(&b.started_at))
}

impl<E: ProcessExecutor> GitHubService<E> {
    /// The checks that say how pull request `key`, which goes into the branch
    /// `base`, would fare without its changes.
    pub fn base_checks(
        &self,
        key: &PullRequestKey,
        base: &str,
        cancellation: &CancellationToken,
    ) -> Result<BaseChecks, GitHubError> {
        key.validate()?;
        let mut variables = Self::pull_request_variables(key);
        variables.push(("base", format!("refs/heads/{base}").into()));
        variables.push(("commits", GraphQlValue::Int(COMMITS as i64)));
        let mut data = self.graphql(&key.repository, QUERY, variables, cancellation)?;
        let history = data
            .pointer_mut("/repository/ref/target/history/nodes")
            .and_then(serde_json::Value::as_array_mut)
            .map(std::mem::take)
            .ok_or_else(|| {
                GitHubError::Inspection("GitHub returned no commits of the base branch".into())
            })?;
        let began_at = data
            .pointer_mut("/repository/pullRequest/commits/nodes/0/commit/parents/nodes/0")
            .map(serde_json::Value::take);
        let link = Url::parse(&format!(
            "https://{}/{}/{}",
            key.repository.host, key.repository.owner, key.repository.name
        ))
        .map_err(|error| GitHubError::Inspection(error.to_string()))?;
        Ok(BaseChecks {
            branch: history
                .into_iter()
                .map(|commit| checked(commit, &link))
                .collect::<Result<_, _>>()?,
            began_at: began_at.map(|commit| checked(commit, &link)).transpose()?,
        })
    }
}

fn checked(commit: serde_json::Value, link: &Url) -> Result<Commit, GitHubError> {
    let mut row = serde_json::json!({"commits": {"nodes": [{"commit": commit}]}});
    authored::list_checks(&mut row);
    let checks: Vec<PullRequestCheckRollup> = decode_value(&row["statusCheckRollup"])?;
    Ok(Commit {
        is_cut: row["statusCheckCount"]
            .as_u64()
            .is_some_and(|count| count > checks.len() as u64),
        checks: checks.iter().map(|check| check.summary(link)).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn run(name: &str, conclusion: &str, started: u8) -> Value {
        json!({
            "__typename": "CheckRun", "name": name, "status": "COMPLETED",
            "conclusion": conclusion, "detailsUrl": null,
            "startedAt": format!("2026-11-01T00:{started:02}:00Z"), "completedAt": null,
            "checkSuite": {"workflowRun": {"workflow": {"name": "CI"}}},
        })
    }

    fn commit(checks: &[Value], total: usize) -> Value {
        json!({"statusCheckRollup": {"contexts": {
            "totalCount": total, "pageInfo": {"hasNextPage": false, "endCursor": null},
            "nodes": checks,
        }}})
    }

    struct Base(Value);

    impl ProcessExecutor for Base {
        fn execute(
            &self,
            command: &CommandSpec,
            _: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            assert!(
                command
                    .arguments
                    .iter()
                    .any(|argument| argument == "base=refs/heads/main")
            );
            Ok(ProcessOutput {
                success: true,
                exit_code: Some(0),
                signal: None,
                stdout: json!({"data": {"repository": self.0}})
                    .to_string()
                    .into_bytes(),
                stderr: Vec::new(),
            })
        }
    }

    fn read(branch: &[Value], began_at: Option<Value>) -> BaseChecks {
        let parents: Vec<_> = began_at.into_iter().collect();
        let repository = GitHubRepoKey::new("base-checks.invalid", None, "o", "r").unwrap();
        GitHubService::new(
            "gh",
            Arc::new(Base(json!({
                "ref": {"target": {"history": {"nodes": branch}}},
                "pullRequest": {"commits": {"nodes": [
                    {"commit": {"parents": {"nodes": parents}}},
                ]}},
            }))),
        )
        .base_checks(
            &PullRequestKey::new(repository, 7).unwrap(),
            "main",
            &CancellationToken::new(),
        )
        .unwrap()
    }

    #[test]
    fn the_newest_finished_run_on_the_branch_says_how_a_check_fares() {
        let none = json!({"statusCheckRollup": null});
        let checks = read(
            &[
                none.clone(),
                commit(&[run("test", "CANCELLED", 9)], 1),
                commit(&[run("test", "SUCCESS", 1), run("test", "FAILURE", 2)], 2),
                commit(&[run("test", "SUCCESS", 0), run("lint", "SUCCESS", 0)], 2),
            ],
            Some(commit(
                &[run("lint", "FAILURE", 0), run("docs", "FAILURE", 0)],
                2,
            )),
        );
        assert_eq!(checks.of("CI", "test"), OnBase::Fails);
        // The branch was repaired since the pull request began.
        assert_eq!(checks.of("CI", "lint"), OnBase::Passes);
        assert_eq!(checks.of("CI", "docs"), OnBase::Fails);
        assert_eq!(checks.of("CI", "preview"), OnBase::Never);
        assert_eq!(checks.of("Nightly", "test"), OnBase::Never);
        assert_eq!(checks.of("", "test"), OnBase::Fails);
        assert_eq!(read(&[none], None).of("CI", "test"), OnBase::Never);
    }

    #[test]
    fn a_check_missing_from_a_cut_listing_is_unknown() {
        let checks = read(&[commit(&[run("test", "SUCCESS", 0)], 140)], None);
        assert_eq!(checks.of("CI", "test"), OnBase::Passes);
        assert_eq!(checks.of("CI", "lint"), OnBase::Unknown);
    }
}

//! One act at a time, on a repository whose GitHub is a list of pull requests
//! and, for its branches, a directory.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
};

use serde_json::{Value, json};

use super::*;
use crate::{
    github_identity::{GitHubRepoKey, PullRequestKey},
    process::{CommandSpec, ProcessFailure, ProcessFailureKind, ProcessOutput},
    repository::test_fixture::git::{git, git_output, service},
};

const HEAD: &str = "4505df5630b8da70ceb3767bfa5e7f79fc2de489";
const OTHER_HEAD: &str = "0000df5630b8da70ceb3767bfa5e7f79fc2de489";

/// How GitHub takes the next request to change something.
#[derive(Default)]
enum Answer {
    #[default]
    Does,
    /// It does it, but its answer is lost.
    DoesUnheard,
    /// The same, without doing it.
    Unheard,
    /// A gateway fails, after which nothing says whether it does it.
    Falters,
    Refuses,
}

/// The repository `o/r` on a host of its own, as what is known of a host's
/// limits is shared by a process.
struct Forge {
    host: String,
    pulls: Mutex<Vec<Value>>,
    answer: Mutex<Answer>,
    /// What it was asked to change.
    asked: Mutex<Vec<String>>,
    /// The base, branch, title and text of what was last opened.
    opened_with: Mutex<Vec<String>>,
    /// What the commit of the last merge says.
    merged_with: Mutex<Option<String>>,
    /// Where its branches are, when it has any.
    hub: Mutex<Option<PathBuf>>,
}

impl Forge {
    fn new() -> Arc<Self> {
        static HOSTS: AtomicU32 = AtomicU32::new(0);
        let host = HOSTS.fetch_add(1, Ordering::Relaxed);
        Arc::new(Self {
            host: format!("acts-{host}.invalid"),
            pulls: Mutex::default(),
            answer: Mutex::default(),
            asked: Mutex::default(),
            opened_with: Mutex::default(),
            merged_with: Mutex::default(),
            hub: Mutex::default(),
        })
    }

    /// One with the open pull request #7 at [`HEAD`], into main, that nothing
    /// is in the way of.
    fn with_one() -> Arc<Self> {
        let forge = Self::new();
        forge.has(7, HEAD, "main");
        forge
    }

    fn has(&self, number: u64, head: &str, into: &str) {
        self.pulls.lock().unwrap().push(json!({
            "id": format!("PR_{number}"), "number": number, "title": "Fix it", "body": "",
            "state": "OPEN", "isDraft": false, "headRefName": "fix", "headRefOid": head,
            "headRepository": {"name": "r"}, "headRepositoryOwner": {"login": "o"},
            "baseRefName": into, "baseRefOid": OTHER_HEAD,
            "updatedAt": "2026-01-01T00:00:00Z", "url": self.url(number),
            "mergeStateStatus": "CLEAN",
        }));
    }

    fn change(&self, field: &str, value: Value) {
        self.pulls.lock().unwrap()[0][field] = value;
    }

    fn answers(&self, answer: Answer) {
        *self.answer.lock().unwrap() = answer;
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }

    fn url(&self, number: u64) -> String {
        format!("https://{}/o/r/pull/{number}", self.host)
    }

    fn repository(&self, owner: &str) -> GitHubRepoKey {
        GitHubRepoKey::new(&self.host, None, owner, "r").unwrap()
    }

    fn pull_request(&self) -> PullRequestKey {
        PullRequestKey::new(self.repository("o"), 7).unwrap()
    }

    fn output(success: bool, stdout: String, stderr: &str) -> ProcessOutput {
        ProcessOutput {
            success,
            exit_code: Some(i32::from(!success)),
            signal: None,
            stdout: stdout.into_bytes(),
            stderr: stderr.into(),
        }
    }

    fn lost(command: &CommandSpec) -> ProcessFailure {
        ProcessFailure {
            kind: ProcessFailureKind::Io,
            program: command.program.clone(),
            exit_code: None,
            signal: None,
            stdout: Vec::new(),
            stderr: Vec::new(),
            message: "the connection was lost".into(),
            started: true,
        }
    }

    /// `gh pr create`.
    fn create(
        &self,
        command: &CommandSpec,
        arguments: &[String],
    ) -> Result<ProcessOutput, ProcessFailure> {
        self.asked.lock().unwrap().push("create".into());
        let after = |flag: &str| {
            let at = arguments.iter().position(|it| it == flag).unwrap();
            arguments[at + 1].clone()
        };
        let body = String::from_utf8(command.stdin.clone().unwrap()).unwrap();
        let (base, head) = (after("--base"), after("--head"));
        *self.opened_with.lock().unwrap() = vec![base.clone(), head, after("--title"), body];
        let answer = std::mem::take(&mut *self.answer.lock().unwrap());
        if matches!(answer, Answer::Refuses) {
            return Ok(Self::output(false, String::new(), "GraphQL: Not now\n"));
        }
        if matches!(answer, Answer::Falters) {
            let said = "pull request create failed: HTTP 502: Bad Gateway\n";
            return Ok(Self::output(false, String::new(), said));
        }
        if !matches!(answer, Answer::Unheard) {
            let hub = self.hub.lock().unwrap().clone().unwrap();
            self.has(7, &tip(&hub, "refs/heads/fix"), &base);
        }
        if matches!(answer, Answer::Does) {
            return Ok(Self::output(true, self.url(7) + "\n", ""));
        }
        Err(Self::lost(command))
    }

    fn mutate(&self, name: &str, head: Option<&str>) -> Option<Value> {
        self.asked.lock().unwrap().push(name.into());
        let answer = std::mem::take(&mut *self.answer.lock().unwrap());
        let mut pulls = self.pulls.lock().unwrap();
        let pull = &mut pulls[0];
        if matches!(answer, Answer::Refuses) || head.is_some_and(|head| pull["headRefOid"] != head)
        {
            return Some(json!({"data": {name: null}, "errors":
                [{"type": "UNPROCESSABLE", "message": "Head branch was modified"}]}));
        }
        if !matches!(answer, Answer::Unheard) {
            pull["state"] = match name {
                "mergePullRequest" => json!("MERGED"),
                "closePullRequest" => json!("CLOSED"),
                other => panic!("{other}"),
            };
        }
        matches!(answer, Answer::Does)
            .then(|| json!({"data": {name: {"pullRequest": {"id": pull["id"]}}}}))
    }

    /// What it would have the commit of a merge say.
    fn proposes() -> Value {
        json!({"data": {"node": {
            "mergeHeadline": "Fix it (#7)",
            "mergeBody": "Why.\n\nCo-authored-by: Claude <claude@example.com>",
        }}})
    }

    /// What is read just before it is asked to change something.
    fn read(&self) -> Value {
        let mut pull = self.pulls.lock().unwrap()[0].clone();
        let none = json!({"nodes": [], "pageInfo": {"hasNextPage": false, "endCursor": null}});
        pull["viewerDidAuthor"] = json!(true);
        pull["reviews"] = none.clone();
        pull["files"] = none;
        pull["commits"] = json!({"nodes": [{"commit":
            {"statusCheckRollup": pull.get("rollup").map(|state| json!({"state": state}))}}]});
        json!({"data": {"viewer": {"login": "me"}, "repository": {
            "viewerPermission": "WRITE", "viewerDefaultMergeMethod": "SQUASH",
            "pullRequest": pull,
        }}})
    }
}

impl ProcessExecutor for Forge {
    fn execute(
        &self,
        command: &CommandSpec,
        _: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        let arguments: Vec<_> = command
            .arguments
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        let named: Vec<_> = arguments.iter().map(String::as_str).collect();
        match named[..] {
            ["repo", "view", ..] => {
                let url = format!("https://{}/o/r", self.host);
                let known = json!({"nameWithOwner": "o/r", "url": url});
                return Ok(Self::output(true, known.to_string(), ""));
            }
            ["pr", "create", ..] => return self.create(command, &arguments),
            ["pr", "list", ..] => {
                assert!(named.windows(2).any(|pair| pair == ["--state", "open"]));
                let mut pulls = self.pulls.lock().unwrap().clone();
                pulls.retain(|pull| pull["state"] == "OPEN");
                return Ok(Self::output(true, json!(pulls).to_string(), ""));
            }
            // What it looks like is only looked up for later.
            ["pr", ..] => return Ok(Self::output(false, String::new(), "not now")),
            _ => {}
        }
        let value = |name: &str| {
            named
                .iter()
                .find_map(|argument| argument.strip_prefix(&format!("{name}=")))
        };
        let mutation = value("query")
            .unwrap()
            .strip_prefix("mutation")
            .and_then(|query| query.split_once('{')?.1.split_once('('))
            .map(|(name, _)| name);
        let body = match mutation {
            Some(name) => {
                *self.merged_with.lock().unwrap() = value("headline")
                    .zip(value("body"))
                    .map(|(title, body)| format!("{title}\n\n{body}"));
                self.mutate(name, value("head"))
            }
            None if value("query").unwrap().contains("mergeHeadline") => Some(Self::proposes()),
            None => Some(self.read()),
        };
        let body = body.ok_or_else(|| Self::lost(command))?;
        let success = body.get("errors").is_none();
        Ok(Self::output(success, body.to_string(), ""))
    }
}

fn tip(repository: &Path, name: &str) -> String {
    let output = git_output(repository, &["rev-parse", name]);
    String::from_utf8(output).unwrap().trim().to_owned()
}

fn act(forge: &Arc<Forge>, act: &Act) -> Outcome {
    carry_out(
        act,
        &GitHubService::new("gh", forge.clone()),
        &service(),
        &CancellationToken::new(),
    )
}

/// The person was shown #7 at [`HEAD`], into main.
fn merge(forge: &Arc<Forge>) -> Outcome {
    let shown = Act::Merge {
        pull_request: forge.pull_request(),
        head: HEAD.into(),
        into: "main".into(),
    };
    act(forge, &shown)
}

fn close(forge: &Arc<Forge>) -> Outcome {
    let shown = Act::Close {
        pull_request: forge.pull_request(),
        head: HEAD.into(),
    };
    act(forge, &shown)
}

fn refused(reason: &str) -> Outcome {
    Outcome::Refused {
        reason: reason.into(),
    }
}

#[test]
fn a_pull_request_is_merged_or_closed_once() {
    let forge = Forge::with_one();
    assert_eq!(merge(&forge), Outcome::Merged);
    assert_eq!(merge(&forge), refused("it had already been merged"));
    assert_eq!(forge.asked(), ["mergePullRequest"]);
    // As GitHub proposes it, but for the line that credits an AI.
    let said = forge.merged_with.lock().unwrap().clone();
    assert_eq!(said.as_deref(), Some("Fix it (#7)\n\nWhy."));

    let forge = Forge::with_one();
    assert_eq!(close(&forge), Outcome::Closed);
    assert_eq!(close(&forge), refused("it had been closed"));
    assert_eq!(forge.asked(), ["closePullRequest"]);
}

#[test]
fn commits_nobody_was_shown_are_neither_merged_nor_closed() {
    for decide in [merge, close] {
        let forge = Forge::with_one();
        forge.change("headRefOid", json!(OTHER_HEAD));
        let reason = "its branch has new commits, which you haven't seen yet";
        assert_eq!(decide(&forge), refused(reason));
        assert!(forge.asked().is_empty());
    }
}

/// The base can change between the look and the press, which says where the
/// person was told it goes.
#[test]
fn one_that_goes_elsewhere_by_now_is_not_merged() {
    let forge = Forge::with_one();
    forge.change("baseRefName", json!("release"));
    let reason = "it goes into release by now, not main";
    assert_eq!(merge(&forge), refused(reason));
    assert!(forge.asked().is_empty());
    // Closing it is the same decision wherever it goes.
    assert_eq!(close(&forge), Outcome::Closed);
}

#[test]
fn one_that_is_not_ready_is_refused_and_not_waited_for() {
    let forge = Forge::with_one();
    forge.change("mergeStateStatus", json!("UNSTABLE"));
    for (checks, reason) in [
        ("PENDING", "checks are still running"),
        ("FAILURE", "a check failed"),
    ] {
        forge.change("rollup", json!(checks));
        assert_eq!(merge(&forge), refused(reason));
    }
    // GitHub may let an administrator past the rules it hasn't looked at yet.
    forge.change("mergeStateStatus", json!("UNKNOWN"));
    forge.change("rollup", json!("SUCCESS"));
    let reason = "GitHub is still working out whether it can be";
    assert_eq!(merge(&forge), refused(reason));
    assert!(forge.asked().is_empty());
    // Nor is what GitHub itself refuses asked for again.
    forge.change("mergeStateStatus", json!("CLEAN"));
    forge.answers(Answer::Refuses);
    assert_eq!(merge(&forge), refused("Head branch was modified"));
    assert_eq!(forge.asked().len(), 1);
}

#[test]
fn a_lost_answer_is_said_to_be_one_and_nothing_is_sent_again() {
    for decide in [merge, close] {
        for answer in [Answer::DoesUnheard, Answer::Unheard] {
            let forge = Forge::with_one();
            forge.answers(answer);
            assert_eq!(decide(&forge), Outcome::Unknown { reason: None });
            assert_eq!(forge.asked().len(), 1);
        }
    }
}

/// A project on the computer and the repository it is pushed to.
struct Project {
    directory: tempfile::TempDir,
    forge: Arc<Forge>,
}

impl Project {
    /// On the branch `fix`, which has nothing of its own yet.
    fn new() -> Self {
        let project = Self {
            directory: crate::fixture_tempdir().unwrap(),
            forge: Forge::new(),
        };
        let (app, hub) = (project.app(), project.hub());
        for directory in [&app, &hub] {
            std::fs::create_dir(directory).unwrap();
        }
        *project.forge.hub.lock().unwrap() = Some(hub.clone());
        git(&hub, &["init", "--bare", "--initial-branch=main"]);
        git(&app, &["init", "--initial-branch=main"]);
        let on_github = format!("https://{}/o/r.git", project.forge.host);
        git(&app, &["remote", "add", "origin", &on_github]);
        let instead = format!("url.{}.insteadOf", hub.display());
        git(&app, &["config", &instead, &on_github]);
        project.commit("Begin");
        git(&app, &["push", "origin", "main"]);
        git(&app, &["switch", "--create", "fix"]);
        project
    }

    fn app(&self) -> PathBuf {
        self.directory.path().join("app")
    }

    fn hub(&self) -> PathBuf {
        self.directory.path().join("hub")
    }

    fn commit(&self, message: &str) -> String {
        let app = self.app();
        git(&app, &["commit", "--allow-empty", "--message", message]);
        self.head()
    }

    fn head(&self) -> String {
        tip(&self.app(), "HEAD")
    }

    /// The last commit of the branch on GitHub.
    fn pushed(&self) -> Option<String> {
        let output = git_output(
            &self.hub(),
            &["for-each-ref", "--format=%(objectname)", "refs/heads/fix"],
        );
        let pushed = String::from_utf8(output).unwrap().trim().to_owned();
        (!pushed.is_empty()).then_some(pushed)
    }

    /// The person was shown the branch at `head`, to go into main.
    fn open(&self, head: &str) -> Outcome {
        self.open_in(head, "o", "o")
    }

    /// The same, where `owner` was shown to have main, and `home` the branch.
    fn open_in(&self, head: &str, owner: &str, home: &str) -> Outcome {
        let shown = Act::Open {
            project: self.app().join(".git"),
            branch: "fix".into(),
            head: head.into(),
            into: "main".into(),
            repository: self.forge.repository(owner),
            pushed_to: self.forge.repository(home),
        };
        act(&self.forge, &shown)
    }

    fn opened(&self) -> Outcome {
        Outcome::Opened {
            number: 7,
            url: self.forge.url(7),
        }
    }
}

#[test]
fn a_branch_gets_a_pull_request_which_is_not_merged() {
    let project = Project::new();
    project.commit("Fix the login page\n\nIt forgot who you are.");
    let head = project.commit("Test it");
    assert_eq!(project.open(&head), project.opened());
    assert_eq!(project.pushed(), Some(head));
    let title = "Fix the login page";
    let body = "- Fix the login page\n- Test it";
    assert_eq!(
        *project.forge.opened_with.lock().unwrap(),
        ["main", "fix", title, body]
    );
    assert_eq!(project.forge.asked(), ["create"]);
}

/// Pushing to its branch would put commits into a pull request that the
/// person was never shown.
#[test]
fn a_branch_that_has_a_pull_request_by_now_is_not_pushed_to() {
    for into in ["main", "release"] {
        let project = Project::new();
        let head = project.commit("Fix it");
        project.forge.has(7, OTHER_HEAD, into);
        let reason = format!("#7 is already open for it, into {into}");
        assert_eq!(project.open(&head), refused(&reason));
        assert_eq!(project.pushed(), None);
        assert!(project.forge.asked().is_empty());
    }

    // One that is over is no reason, nor is one from a fork's branch.
    let project = Project::new();
    let head = project.commit("Fix it");
    project.forge.has(5, OTHER_HEAD, "main");
    project
        .forge
        .change("headRepositoryOwner", json!({"login": "someone"}));
    project.forge.has(6, OTHER_HEAD, "main");
    project.forge.pulls.lock().unwrap()[1]["state"] = json!("CLOSED");
    assert_eq!(project.open(&head), project.opened());
}

#[test]
fn commits_nobody_was_shown_are_neither_pushed_nor_overwritten() {
    let project = Project::new();
    let head = project.commit("Fix it");
    let later = project.commit("Not looked at");
    let reason = "it has other commits by now, which you haven't seen yet";
    assert_eq!(project.open(&head), refused(reason));
    assert_eq!(project.pushed(), None);

    // Somebody else pushed to the branch.
    let app = project.app();
    git(&app, &["push", "origin", "fix"]);
    git(&app, &["reset", "--hard", &head]);
    let reason = "origin has commits on this branch that you haven't seen yet";
    assert_eq!(project.open(&head), refused(reason));
    assert_eq!(project.pushed(), Some(later));
    assert!(project.forge.asked().is_empty());
}

/// A remote or `gh repo set-default` can change where a branch goes.
#[test]
fn a_branch_that_goes_elsewhere_by_now_is_not_pushed() {
    let project = Project::new();
    let head = project.commit("Fix it");
    for (owner, home, reason) in [
        ("p", "o", "it would be in o/r by now, not p/r"),
        ("o", "p", "it would be pushed to o/r by now, not p/r"),
    ] {
        assert_eq!(project.open_in(&head, owner, home), refused(reason));
    }
    assert_eq!(project.pushed(), None);
    assert!(project.forge.asked().is_empty());
}

#[test]
fn what_cannot_get_a_pull_request_says_why() {
    let project = Project::new();
    let begun = project.head();
    assert_eq!(project.open(&begun), refused("main already has all of it"));

    let head = project.commit("Fix it");
    project.forge.answers(Answer::Refuses);
    let Outcome::Refused { reason } = project.open(&head) else {
        panic!("GitHub refused it");
    };
    assert!(
        reason.starts_with("the branch was pushed, but ") && reason.contains("Not now"),
        "{reason}"
    );
    assert_eq!(project.forge.asked(), ["create"]);

    let app = project.app();
    git(&app, &["switch", "main"]);
    git(&app, &["branch", "--delete", "--force", "fix"]);
    assert_eq!(project.open(&head), refused("the branch is gone"));
    git(&app, &["remote", "remove", "origin"]);
    let reason = "its project has no remote to push it to";
    assert_eq!(project.open(&head), refused(reason));
}

/// GitHub says what came of it when its answer was lost.
#[test]
fn a_pull_request_that_opened_unheard_is_found_and_no_second_is_asked_for() {
    for answer in [Answer::Unheard, Answer::Falters] {
        let project = Project::new();
        let head = project.commit("Fix it");
        project.forge.answers(answer);
        assert!(matches!(
            project.open(&head),
            Outcome::Unknown { reason: Some(_) }
        ));
        assert_eq!(project.forge.asked(), ["create"]);
    }

    let unheard = Project::new();
    let head = unheard.commit("Fix it");
    unheard.forge.answers(Answer::DoesUnheard);
    let outcome = unheard.open(&head);
    assert_eq!(unheard.forge.asked(), ["create"]);
    assert_eq!(outcome, unheard.opened());
}

/// The repository's own hooks run where the branch's files are.
#[test]
fn a_branch_in_a_worktree_is_pushed_from_there() {
    use std::os::unix::fs::PermissionsExt;

    let project = Project::new();
    let head = project.commit("Fix it");
    let app = project.app();
    git(&app, &["switch", "main"]);
    let worktree = project.directory.path().join("worktree");
    git(
        &app,
        &["worktree", "add", worktree.to_str().unwrap(), "fix"],
    );
    std::fs::write(worktree.join("only-here"), "").unwrap();
    let hook = app.join(".git/hooks/pre-push");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\ntest -f only-here\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(project.open(&head), project.opened());

    std::fs::remove_file(worktree.join("only-here")).unwrap();
    project.forge.pulls.lock().unwrap().clear();
    git(&worktree, &["commit", "--allow-empty", "--message", "More"]);
    let later = tip(&worktree, "HEAD");
    assert!(matches!(project.open(&later), Outcome::Refused { .. }));
    assert_eq!(project.pushed(), Some(head));
}

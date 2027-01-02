use std::path::Path;

use url::Url;

use cagents::{
    github::{GitHubRepoKey, PullRequest},
    github_identity::PullRequestKey,
    process::{CancellationToken, CommandSpec, ProcessFailureKind, process_failure},
    repository::{GitHubRead, HeadState, RepositoryReply, RepositoryService, git_failure},
    work::{self, Forge, Item},
};

use super::*;
use crate::mobile_bridge::board::tests::{Computer, git, pull_request};

/// A computer whose `feature` branch can be pushed to a bare repository,
/// with Git's answers for real and GitHub's given.
struct Desk {
    computer: Computer,
    remote: tempfile::TempDir,
    github: GitHubAvailability,
    created: Vec<CreatePullRequestRequest>,
    /// What gh says instead of creating the next pull request.
    refusal: Option<&'static str>,
    /// Runs in the checkout before the next change, while the phone's request
    /// waits, as an agent might.
    first: Option<fn(&Path)>,
    /// Runs in the checkout once it has been changed next.
    meanwhile: Option<fn(&Path)>,
    /// The branch the project says its others start from.
    base: &'static str,
    /// Whether the next change's answer is lost.
    lost: bool,
    /// Whether reading where a branch is pushed, or what is there, fails.
    unreadable: Option<Unreadable>,
}

#[derive(Clone, Copy, PartialEq)]
enum Unreadable {
    PushRemote,
    PushPreview,
}

impl Desk {
    fn new() -> Self {
        let computer = Computer::new();
        let remote = tempfile::tempdir().unwrap();
        let root = computer.root();
        git(remote.path(), &["init", "--quiet", "--bare"]);
        for (key, value) in [
            ("user.name", "Ada"),
            ("user.email", "ada@example.invalid"),
            ("commit.gpgsign", "false"),
            ("core.hooksPath", ".git/hooks"),
        ] {
            git(root, &["config", key, value]);
        }
        let address = remote.path().to_str().unwrap();
        git(root, &["remote", "add", "origin", address]);
        git(root, &["push", "--quiet", "origin", "main"]);
        Self {
            computer,
            remote,
            github: GitHubAvailability::NotAssociated,
            created: Vec::new(),
            refusal: None,
            first: None,
            meanwhile: None,
            base: "origin/main",
            lost: false,
            unreadable: None,
        }
    }

    /// One whose `origin` says it is on GitHub. Nothing is asked of it there.
    fn on_github() -> Self {
        let mut desk = Self::new();
        git(
            desk.root(),
            &["push", "--quiet", "--set-upstream", "origin", "feature"],
        );
        desk.origin("https://ada:hunter2@github.com/acme/shop.git");
        desk.github = GitHubAvailability::Ready {
            repository_key: GitHubRepoKey::new("github.com", None, "acme", "shop").unwrap(),
            pull_requests: Vec::new(),
            read: None,
        };
        desk
    }

    fn root(&self) -> &Path {
        self.computer.root()
    }

    fn origin(&self, address: &str) {
        git(self.root(), &["remote", "set-url", "origin", address]);
    }

    fn on_remote(&self, branch: &str) -> String {
        git(self.remote.path(), &["rev-parse", branch])
    }

    fn act(
        &mut self,
        item: &Item,
        call: impl FnOnce(String) -> api::Call,
    ) -> Result<api::Reply, api::Error> {
        let mut board = self.computer.board(vec![item.clone()]);
        board.projects[0].base = Some(self.base.into());
        board.projects[0].forge = Forge::Pending;
        let call = call(board::item_id(item));
        Request::of(call).unwrap().answer(&board, self)
    }

    fn next(&mut self) -> api::WorkNext {
        let item = self.computer.item();
        self.next_of(&item)
    }

    fn next_of(&mut self, item: &Item) -> api::WorkNext {
        *self
            .act(item, |item| api::Call::ReadWorkNext { item })
            .unwrap()
            .next
            .unwrap()
    }

    fn commit(&mut self, seen: &str, staged_only: bool) -> Result<String, api::Error> {
        let item = self.computer.item();
        self.act(&item, |item| api::Call::CommitWork {
            item,
            seen: seen.into(),
            message: "Say it".into(),
            staged_only,
        })
        .map(|reply| reply.done.unwrap().text)
    }

    fn push(&mut self, seen: &str) -> Result<String, api::Error> {
        let item = self.computer.item();
        self.act(&item, |item| api::Call::PushWork {
            item,
            seen: seen.into(),
        })
        .map(|reply| reply.done.unwrap().text)
    }

    fn open(&mut self, seen: &str) -> Result<api::WorkDone, api::Error> {
        let item = self.computer.item();
        self.act(&item, |item| api::Call::OpenPullRequest {
            item,
            seen: seen.into(),
            title: " Digits ".into(),
            body: "All of them.".into(),
            draft: true,
        })
        .map(|reply| *reply.done.unwrap())
    }
}

impl Repository for Desk {
    fn ask(&mut self, request: RepositoryRequest) -> Result<RepositoryReply, api::Error> {
        let read = match &request {
            RepositoryRequest::PushRemote { .. } => Some(Unreadable::PushRemote),
            RepositoryRequest::PushPreview { .. } => Some(Unreadable::PushPreview),
            _ => None,
        };
        if read.is_some() && read == self.unreadable {
            return Err(unavailable("git config failed."));
        }
        match request {
            RepositoryRequest::GitHub { .. } => Ok(RepositoryReply::GitHub(GitHubRead {
                availability: self.github.clone(),
                head_repositories: Vec::new(),
            })),
            RepositoryRequest::CommitFiles {
                worktree,
                oid,
                parent,
            } => {
                let git = RepositoryService::system("git");
                let never = CancellationToken::new();
                let files = git.commit_diff_entries(&worktree, &oid, parent.as_ref(), &never);
                Ok(RepositoryReply::Files(files.unwrap()))
            }
            request => self.computer.ask(request),
        }
    }
}

impl Change for Desk {
    fn change(
        &mut self,
        request: RepositoryRequest,
        what: &str,
    ) -> Result<RepositoryReply, api::Error> {
        let service = RepositoryService::system("git");
        let never = CancellationToken::new();
        if let Some(first) = self.first.take() {
            first(self.root());
        }
        let reply = match request {
            // The daemon's own of these three isn't part of this lane.
            RepositoryRequest::Stage(request) => {
                let paths: Vec<_> = request
                    .selection
                    .iter()
                    .flat_map(|selected| [Some(&selected.path), selected.old_path.as_ref()])
                    .flatten()
                    .cloned()
                    .collect();
                let stage = ["add", "--all", "--"].map(std::ffi::OsString::from);
                let stage = service.git_literal_mutation(
                    &request.worktree,
                    stage
                        .into_iter()
                        .chain(paths.iter().map(|path| path.as_path().into())),
                );
                let output = service.run(&stage, &never).unwrap();
                RepositoryReply::Mutation(if output.success {
                    MutationOutcome::Applied { paths }
                } else {
                    MutationOutcome::NotApplied {
                        failure: git_failure(&stage, output).into(),
                    }
                })
            }
            RepositoryRequest::Unstage(request) => {
                let paths: Vec<_> = request
                    .selection
                    .into_iter()
                    .map(|selected| selected.path)
                    .collect();
                let unstage = ["reset", "--quiet", "--"].map(std::ffi::OsString::from);
                let unstage = service.git_literal_mutation(
                    &request.worktree,
                    unstage
                        .into_iter()
                        .chain(paths.iter().map(|path| path.as_path().into())),
                );
                let output = service.run(&unstage, &never).unwrap();
                RepositoryReply::Mutation(if output.success {
                    MutationOutcome::Applied { paths }
                } else {
                    MutationOutcome::NotApplied {
                        failure: git_failure(&unstage, output).into(),
                    }
                })
            }
            RepositoryRequest::Commit {
                request,
                amend: false,
                amends: None,
                shown: Some(shown),
            } => {
                let branch = git(&request.worktree, &["symbolic-ref", "--short", "HEAD"]);
                assert_eq!(shown.operation, None);
                assert!(
                    matches!(&shown.head, HeadState::Branch { name, .. } if *name == branch),
                    "{shown:?}"
                );
                let commit = service
                    .git_literal_mutation(&request.worktree, ["commit", "--quiet", "--message"])
                    .arg(&request.message);
                let output = service.run(&commit, &never).unwrap();
                RepositoryReply::Commit(if output.success {
                    let oid = git(&request.worktree, &["rev-parse", "HEAD"]);
                    CommitOutcome::Created {
                        oid: Oid::parse_object(&oid).unwrap(),
                        warnings: Vec::new(),
                    }
                } else {
                    CommitOutcome::NotCreated {
                        failure: git_failure(&commit, output).into(),
                    }
                })
            }
            RepositoryRequest::PushCommit { request, commit } => {
                RepositoryReply::Push(service.push_commit(&request, &commit, &never).unwrap())
            }
            RepositoryRequest::CreatePullRequest { .. } if self.refusal.is_some() => {
                let said = self.refusal.take().unwrap_or_default();
                let mut failure = process_failure(
                    &CommandSpec::new("gh"),
                    ProcessFailureKind::Exit,
                    "process exited with status 1",
                    true,
                );
                failure.exit_code = Some(1);
                failure.stderr = said.into();
                RepositoryReply::PullRequestCreated(Ok(PullRequestCreationOutcome::NotCreated {
                    failure,
                    existing: None,
                }))
            }
            RepositoryRequest::CreatePullRequest { request, .. } => {
                let repository = request.repository.clone();
                self.created.push(request);
                RepositoryReply::PullRequestCreated(Ok(PullRequestCreationOutcome::Created {
                    key: PullRequestKey {
                        repository,
                        number: 9,
                    },
                    url: Url::parse("https://github.com/acme/shop/pull/9").unwrap(),
                    pull_request: None,
                    normalization_warning: None,
                }))
            }
            request => panic!("a phone's change asked for {request:?}"),
        };
        if let Some(meanwhile) = self.meanwhile.take() {
            meanwhile(self.root());
        }
        if std::mem::take(&mut self.lost) {
            return Err(unsure(what, "the connection closed"));
        }
        Ok(reply)
    }
}

fn names(files: &[api::FileChange]) -> Vec<&str> {
    files.iter().map(|file| file.path.as_str()).collect()
}

fn subjects(commits: &[api::WorkCommit]) -> Vec<&str> {
    commits.iter().map(|commit| &*commit.subject).collect()
}

#[test]
fn everything_shown_is_committed_and_nothing_twice() {
    let mut desk = Desk::new();
    desk.computer.write("count", "1\n2\n3\n");
    desk.computer.write("notes.md", "Digits\n");
    git(desk.root(), &["rm", "--quiet", "new name"]);

    let offer = desk.next().commit.unwrap();
    assert_eq!(offer.branch, "feature");
    assert_eq!(names(&offer.files), ["count", "new name", "notes.md"]);
    assert_eq!(names(&offer.staged), ["new name"]);

    let done = desk.commit(&offer.seen, false).unwrap();

    assert_eq!(done, "Committed 3 files to feature.");
    let root = desk.root();
    assert_eq!(git(root, &["status", "--porcelain"]), "");
    assert_eq!(git(root, &["log", "-1", "--format=%B"]), "Say it");
    assert!(desk.next().commit.is_none());
    // As after a lost answer.
    let again = desk.commit(&offer.seen, false).unwrap_err();
    assert_eq!(again.code, api::ErrorCode::BadRequest);
    assert!(again.message.starts_with("Nothing was committed"));
}

#[test]
fn what_is_staged_can_be_committed_alone() {
    let mut desk = Desk::new();
    desk.computer.write("count", "1\n2\n3\n");
    git(desk.root(), &["add", "count"]);
    let all_staged = desk.next().commit.unwrap();
    assert!(all_staged.staged.is_empty(), "it is everything");
    desk.computer.write("notes.md", "Digits\n");

    let offer = desk.next().commit.unwrap();
    let done = desk.commit(&offer.seen, true).unwrap();

    assert_eq!(done, "Committed 1 file to feature.");
    let left = desk.next().commit.unwrap();
    assert_eq!(names(&left.files), ["notes.md"]);
    // Asked for what isn't there, it doesn't commit the rest instead.
    let refused = desk.commit(&left.seen, true).unwrap_err();
    assert_eq!(refused.code, api::ErrorCode::BadRequest);
    assert_eq!(names(&desk.next().commit.unwrap().files), ["notes.md"]);
}

#[test]
fn more_staged_than_can_be_listed_is_committed_alone_too() {
    let mut desk = Desk::new();
    for file in 0..MAX_FILES + 2 {
        desk.computer.write(&format!("many {file:04}"), "Digits\n");
    }
    git(desk.root(), &["add", "."]);
    desk.computer.write("notes.md", "Digits\n");

    let offer = desk.next().commit.unwrap();
    // A phone that doesn't know there are more must not take these for all.
    assert!(offer.staged.is_empty());
    let first = offer.first_staged.unwrap();
    assert_eq!((first.files.len(), first.more_files), (MAX_FILES, 2));
    assert_eq!(first.files[0].path, "many 0000");
    assert_eq!(offer.more_files, 3);

    let done = desk.commit(&offer.seen, true).unwrap();

    assert_eq!(done, "Committed 1002 files to feature.");
    let left = desk.next().commit.unwrap();
    assert_eq!(names(&left.files), ["notes.md"]);
    assert_eq!(left.first_staged, None);
}

#[test]
fn a_commit_of_other_than_what_was_shown_is_refused() {
    let mut desk = Desk::new();
    desk.computer.write("count", "1\n2\n3\n");
    let offer = desk.next().commit.unwrap();
    let before = desk.computer.oid("HEAD");

    desk.computer.write("more", "Another\n");
    let refused = desk.commit(&offer.seen, false).unwrap_err();
    assert!(refused.message.contains("changed since you looked"));

    // An agent stages something else while the phone's files are staged.
    let offer = desk.next().commit.unwrap();
    desk.meanwhile = Some(|root| {
        std::fs::write(root.join("late"), "Later\n").unwrap();
        git(root, &["add", "late"]);
    });
    let refused = desk.commit(&offer.seen, false).unwrap_err();
    assert!(refused.message.contains("changed since you looked"));
    assert_eq!(desk.computer.oid("HEAD"), before);
    let staged = git(desk.root(), &["diff", "--cached", "--name-only"]);
    assert_eq!(staged, "late", "only what the agent staged stays so");
}

#[cfg(unix)]
fn before_commits(root: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    let hook = root.join(".git/hooks/pre-commit");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
#[test]
fn a_file_staged_while_the_commit_was_made_is_named() {
    let mut desk = Desk::new();
    before_commits(desk.root(), "echo Late > late && git add late");
    desk.computer.write("count", "1\n2\n3\n");
    let offer = desk.next().commit.unwrap();

    let done = desk.commit(&offer.seen, false).unwrap();

    assert_eq!(
        done,
        "Committed 2 files to feature. late went with it too, staged while the commit was being \
         made."
    );
}

#[cfg(unix)]
#[test]
fn a_hook_that_refuses_a_commit_is_heard() {
    let mut desk = Desk::new();
    before_commits(
        desk.root(),
        "seq 1 2000 >&2; echo 'count is not sorted' >&2; exit 1",
    );
    desk.computer.write("count", "3\n2\n1\n");

    let offer = desk.next().commit.unwrap();
    let refused = desk.commit(&offer.seen, false).unwrap_err();

    assert_eq!(refused.code, api::ErrorCode::Unavailable);
    assert!(refused.message.starts_with("Nothing was committed: "));
    assert!(refused.message.ends_with("\n2000\ncount is not sorted"));
    assert!(refused.message.chars().count() < 1_100);
}

#[cfg(unix)]
#[test]
fn a_commit_that_is_refused_leaves_staged_what_was() {
    let mut desk = Desk::new();
    before_commits(desk.root(), "echo Unsorted >&2; exit 1");
    let root = desk.root().to_owned();
    // Staged by the person, as a deletion and a file.
    git(&root, &["rm", "--quiet", "new name"]);
    desk.computer.write("theirs", "Mine\n");
    git(&root, &["add", "theirs"]);
    desk.computer.write("count", "3\n2\n1\n");
    desk.computer.write("notes.md", "Digits\n");
    let before = git(&root, &["status", "--porcelain"]);

    let offer = desk.next().commit.unwrap();
    let refused = desk.commit(&offer.seen, false).unwrap_err();

    assert_eq!(refused.message, "Nothing was committed: Unsorted");
    assert_eq!(git(&root, &["status", "--porcelain"]), before);
    assert_eq!(desk.next().commit.unwrap(), offer);

    // What was staged of a file is lost to the whole of it, which is said.
    git(&root, &["add", "count"]);
    desk.computer.write("count", "3\n2\n1\n0\n");
    let offer = desk.next().commit.unwrap();
    let refused = desk.commit(&offer.seen, false).unwrap_err();
    assert_eq!(
        refused.message,
        "Nothing was committed: Unsorted\n1 file staged in part before is staged whole now."
    );
    assert_eq!(
        git(&root, &["diff", "--cached", "--name-only"]),
        "count\nnew name\ntheirs"
    );
}

#[cfg(unix)]
#[test]
fn files_that_stay_staged_after_a_refused_commit_are_said_to() {
    let mut desk = Desk::new();
    before_commits(
        desk.root(),
        "touch .git/index.lock; echo Unsorted >&2; exit 1",
    );
    desk.computer.write("count", "3\n2\n1\n");

    let offer = desk.next().commit.unwrap();
    let refused = desk.commit(&offer.seen, false).unwrap_err();

    assert_eq!(
        refused.message,
        "Nothing was committed: Unsorted\nIts files may still be staged."
    );
}

#[test]
fn what_an_agent_staged_stays_so_when_the_phones_files_could_not_be() {
    let mut desk = Desk::new();
    desk.computer.write("count", "3\n2\n1\n");
    let offer = desk.next().commit.unwrap();
    desk.first = Some(|root| {
        git(root, &["add", "count"]);
        std::fs::write(root.join(".git/index.lock"), "").unwrap();
    });
    desk.meanwhile = Some(|root| std::fs::remove_file(root.join(".git/index.lock")).unwrap());

    let refused = desk.commit(&offer.seen, false).unwrap_err();

    assert!(
        refused.message.contains("index.lock"),
        "{}",
        refused.message
    );
    let staged = git(desk.root(), &["diff", "--cached", "--name-only"]);
    assert_eq!(staged, "count");
}

#[cfg(unix)]
#[test]
fn what_an_agent_stages_while_a_hook_runs_stays_staged() {
    let mut desk = Desk::new();
    before_commits(
        desk.root(),
        "echo Newer > count; git add count; echo Unsorted >&2; exit 1",
    );
    desk.computer.write("count", "3\n2\n1\n");
    desk.computer.write("notes.md", "Digits\n");
    let offer = desk.next().commit.unwrap();

    let refused = desk.commit(&offer.seen, false).unwrap_err();

    assert_eq!(
        refused.message,
        "Nothing was committed: Unsorted\n1 file was staged again meanwhile and stays staged."
    );
    let root = desk.root();
    let staged = git(root, &["diff", "--cached", "--name-only"]);
    assert_eq!(staged, "count", "notes.md is unstaged again");
    assert_eq!(git(root, &["show", ":count"]), "Newer");
}

#[cfg(unix)]
#[test]
fn a_file_staged_while_a_commit_was_refused_is_named() {
    let mut desk = Desk::new();
    let root = desk.root().to_owned();
    before_commits(
        &root,
        "echo Late > late && git add late; echo Unsorted >&2; exit 1",
    );
    desk.computer.write("count", "3\n2\n1\n");
    let offer = desk.next().commit.unwrap();

    let refused = desk.commit(&offer.seen, false).unwrap_err();

    assert_eq!(
        refused.message,
        "Nothing was committed: Unsorted\nAlso staged meanwhile: late."
    );
    let staged = git(&root, &["diff", "--cached", "--name-only"]);
    assert_eq!(staged, "late", "count is unstaged again");

    // The phone stages nothing where all of it is staged, or for that alone.
    before_commits(
        &root,
        "touch later latest && git add later latest; echo Unsorted >&2; exit 1",
    );
    git(&root, &["add", "count"]);
    let offer = desk.next().commit.unwrap();
    let refused = desk.commit(&offer.seen, false).unwrap_err();
    assert_eq!(
        refused.message,
        "Nothing was committed: Unsorted\nAlso staged meanwhile: later and 1 more file."
    );
    git(&root, &["reset", "--quiet", "--", "later", "latest"]);
    let offer = desk.next().commit.unwrap();
    let refused = desk.commit(&offer.seen, true).unwrap_err();
    assert_eq!(
        refused.message,
        "Nothing was committed: Unsorted\nAlso staged meanwhile: later and 1 more file."
    );
    let staged = git(&root, &["diff", "--cached", "--name-only"]);
    assert_eq!(staged, "count\nlate\nlater\nlatest");
}

/// The index had what neither the checkout nor the last commit does.
#[cfg(unix)]
#[test]
fn what_a_refused_commit_lost_from_the_index_is_said() {
    let mut desk = Desk::new();
    before_commits(desk.root(), "echo Unsorted >&2; exit 1");
    let root = desk.root().to_owned();
    desk.computer.write("count", "3\n2\n1\n");
    git(&root, &["add", "count"]);
    git(
        &root,
        &["restore", "--source=HEAD", "--worktree", "--", "count"],
    );
    git(&root, &["rm", "--quiet", "--cached", "new name"]);
    desk.computer.write("notes.md", "Digits\n");
    let offer = desk.next().commit.unwrap();

    let refused = desk.commit(&offer.seen, false).unwrap_err();

    assert_eq!(
        refused.message,
        "Nothing was committed: Unsorted\n2 files that were staged before aren't any more."
    );
    assert_eq!(git(&root, &["status", "--porcelain"]), "?? notes.md");
}

#[test]
fn a_commit_whose_answer_is_lost_has_nothing_unstaged() {
    let mut desk = Desk::new();
    desk.computer.write("count", "1\n2\n3\n");
    let offer = desk.next().commit.unwrap();
    // The first change stages the files.
    desk.lost = true;

    let lost = desk.commit(&offer.seen, false).unwrap_err();

    assert_eq!(lost.code, api::ErrorCode::OutcomeUnknown);
    let staged = git(desk.root(), &["diff", "--cached", "--name-only"]);
    assert_eq!(staged, "count");
}

#[test]
fn a_new_branch_is_pushed_under_its_own_name() {
    let mut desk = Desk::new();
    // As `git switch -c feature origin/main` leaves it.
    git(
        desk.root(),
        &["branch", "--quiet", "--set-upstream-to=origin/main"],
    );
    let next = desk.next();
    let offer = next.push.unwrap();
    assert_eq!(subjects(&offer.commits), ["Name it", "Count in digits"]);
    assert!(offer.creates);
    assert_eq!(
        (&*offer.remote, &*offer.remote_branch),
        ("origin", "feature")
    );
    assert_eq!(offer.address, desk.remote.path().to_str().unwrap());
    assert_eq!(next.pull_request, None, "its commits aren't there yet");
    let main = desk.on_remote("main");

    let done = desk.push(&offer.seen).unwrap();

    assert_eq!(done, "Pushed to origin/feature.");
    assert_eq!(desk.on_remote("feature"), desk.computer.oid("feature"));
    assert_eq!(desk.on_remote("main"), main);
    assert_eq!(desk.next(), api::WorkNext::default());

    desk.computer.write("count", "1\n2\n3\n");
    let offer = desk.next().commit.unwrap();
    desk.commit(&offer.seen, false).unwrap();
    let offer = desk.next().push.unwrap();
    assert_eq!(subjects(&offer.commits), ["Say it"]);
    assert!(!offer.creates);
}

#[test]
fn commits_of_a_base_the_remote_lacks_are_shown_as_going_too() {
    let mut desk = Desk::new();
    desk.base = "main";
    // The project's own main is ahead of the remote's, by the older of the two.
    git(
        desk.root(),
        &["branch", "--quiet", "--force", "main", "feature~1"],
    );
    let offer = desk.next().push.unwrap();
    assert_eq!(subjects(&offer.commits), ["Name it", "Count in digits"]);
    assert!(!offer.more_commits);

    // Where nothing says what the remote has, the list doesn't pass for all of it.
    git(
        desk.root(),
        &["update-ref", "-d", "refs/remotes/origin/main"],
    );
    let offer = desk.next().push.unwrap();
    assert_eq!(subjects(&offer.commits), ["Name it"]);
    assert!(offer.more_commits);
    assert_eq!(offer.earlier_commits, None);
}

#[test]
fn commits_too_many_to_list_are_counted() {
    let mut desk = Desk::new();
    for _ in 0..110 {
        git(
            desk.root(),
            &["commit", "--quiet", "--allow-empty", "-m", "One of many"],
        );
    }

    let offer = desk.next().push.unwrap();

    assert_eq!(offer.commits.len(), 100);
    assert!(offer.more_commits);
    assert_eq!(offer.earlier_commits, Some(12));
}

#[test]
fn tags_the_configuration_would_add_are_not_pushed() {
    let mut desk = Desk::new();
    git(desk.root(), &["config", "push.followTags", "true"]);
    git(desk.root(), &["tag", "-a", "v1", "-m", "v1", "feature"]);
    let offer = desk.next().push.unwrap();

    desk.push(&offer.seen).unwrap();

    assert_eq!(git(desk.remote.path(), &["tag", "--list"]), "");
}

/// Someone else couldn't check out what was pushed.
#[test]
fn a_push_is_refused_for_submodule_commits_nobody_else_has() {
    for (key, value) in [
        ("push.recurseSubmodules", "check"),
        ("push.recurseSubmodules", "on-demand"),
        ("submodule.recurse", "true"),
    ] {
        let mut desk = Desk::new();
        let lib = desk.root().join("lib");
        std::fs::create_dir(&lib).unwrap();
        git(&lib, &["init", "--quiet"]);
        git(&lib, &["config", "user.name", "Ada"]);
        git(&lib, &["config", "user.email", "ada@example.invalid"]);
        git(&lib, &["config", "commit.gpgsign", "false"]);
        git(&lib, &["commit", "--quiet", "--allow-empty", "-m", "One"]);
        git(&lib, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&lib, &["commit", "--quiet", "--allow-empty", "-m", "Two"]);
        git(desk.root(), &["add", "lib"]);
        git(desk.root(), &["commit", "--quiet", "-m", "Use lib"]);
        git(desk.root(), &["config", key, value]);

        // Said before the push is offered.
        let next = desk.next();
        assert_eq!(next.push, None);
        assert_eq!(
            next.blocked.as_deref(),
            Some("The lib submodule is at a commit no remote has. Push that one first.")
        );

        git(&lib, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        let offer = desk.next().push.unwrap();
        // Git finds it too, where it changed since.
        desk.first = Some(|root| {
            let lib = root.join("lib");
            git(&lib, &["update-ref", "refs/remotes/origin/main", "HEAD~1"]);
        });
        let refused = desk.push(&offer.seen).unwrap_err();
        assert_eq!(refused.code, api::ErrorCode::Unavailable);
        assert_eq!(
            refused.message,
            "Nothing was pushed: The lib submodule is at a commit no remote has. Push that one \
             first"
        );
        assert_eq!(
            git(desk.remote.path(), &["branch", "--list", "feature"]),
            ""
        );

        git(&lib, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        desk.push(&offer.seen).unwrap();
        assert_eq!(
            desk.on_remote("feature"),
            git(desk.root(), &["rev-parse", "HEAD"])
        );
    }
}

#[test]
fn a_branch_started_from_anothers_is_not_pushed_onto_it() {
    let mut desk = Desk::new();
    let root = desk.root();
    git(root, &["push", "--quiet", "origin", "main:develop"]);
    git(root, &["fetch", "--quiet"]);
    git(
        root,
        &["branch", "--quiet", "--set-upstream-to=origin/develop"],
    );
    let develop = desk.on_remote("develop");

    let offer = desk.next().push.unwrap();
    assert!(offer.creates);
    assert_eq!(offer.remote_branch, "feature");
    desk.push(&offer.seen).unwrap();

    assert_eq!(desk.on_remote("develop"), develop);
    assert_eq!(desk.on_remote("feature"), desk.computer.oid("feature"));
    let follows = ["rev-parse", "--abbrev-ref", "feature@{upstream}"];
    assert_eq!(git(desk.root(), &follows), "origin/feature");
}

#[test]
fn a_commit_made_while_the_push_waits_is_not_pushed() {
    let mut desk = Desk::new();
    let offer = desk.next().push.unwrap();
    desk.first = Some(|root| {
        git(
            root,
            &["commit", "--quiet", "--allow-empty", "-m", "Unseen"],
        );
    });

    let refused = desk.push(&offer.seen).unwrap_err();

    assert!(refused.message.starts_with("Nothing was pushed"));
    let branches = git(desk.remote.path(), &["branch", "--list", "feature"]);
    assert_eq!(branches, "");
}

#[test]
fn a_remote_with_more_addresses_than_the_one_shown_is_not_pushed_to() {
    let two_addresses: fn(&Path) = |root| {
        for address in ["/somewhere", "/somewhere/else"] {
            git(root, &["config", "--add", "remote.origin.pushurl", address]);
        }
    };
    let mut desk = Desk::new();
    two_addresses(desk.root());
    let next = desk.next();
    assert_eq!(next.push, None);
    assert!(next.blocked.unwrap().contains("one address"));

    let mut desk = Desk::new();
    let offer = desk.next().push.unwrap();
    desk.first = Some(two_addresses);
    let refused = desk.push(&offer.seen).unwrap_err();

    assert!(
        refused.message.contains("one address"),
        "{}",
        refused.message
    );
    let branches = git(desk.remote.path(), &["branch", "--list", "feature"]);
    assert_eq!(branches, "");
}

#[test]
fn the_address_a_push_is_sent_to_is_shown() {
    let mut desk = Desk::new();
    let elsewhere = tempfile::tempdir().unwrap();
    git(elsewhere.path(), &["init", "--quiet", "--bare"]);
    let [here, there] =
        [desk.remote.path(), elsewhere.path()].map(|path| path.to_str().unwrap().to_owned());
    // Where it is fetched from has all of it already.
    git(desk.root(), &["push", "--quiet", "origin", "feature"]);
    assert_eq!(desk.next().push, None);
    let rewrite = format!("url.{there}.pushInsteadOf");
    git(desk.root(), &["config", &rewrite, &here]);

    let offer = desk.next().push.unwrap();
    assert_eq!(offer.address, there);
    assert!(offer.creates);
    assert_eq!(subjects(&offer.commits), ["Name it", "Count in digits"]);
    assert!(offer.more_commits, "main isn't there either");
    desk.push(&offer.seen).unwrap();

    assert_eq!(
        git(elsewhere.path(), &["rev-parse", "feature"]),
        desk.computer.oid("feature")
    );
    assert_eq!(desk.next(), api::WorkNext::default(), "it is there now");

    git(
        desk.root(),
        &["commit", "--quiet", "--allow-empty", "-m", "One more"],
    );
    let before = desk.on_remote("feature");
    let offer = desk.next().push.unwrap();
    assert!(!offer.creates);
    assert_eq!(subjects(&offer.commits), ["One more"]);
    desk.push(&offer.seen).unwrap();
    assert_eq!(desk.on_remote("feature"), before);
}

#[test]
fn a_branch_is_pushed_to_the_fork_it_is_set_to() {
    for key in ["branch.feature.pushRemote", "remote.pushDefault"] {
        let mut desk = Desk::new();
        let fork = tempfile::tempdir().unwrap();
        git(fork.path(), &["init", "--quiet", "--bare"]);
        let root = desk.root();
        git(
            root,
            &["push", "--quiet", "--set-upstream", "origin", "feature"],
        );
        let address = fork.path().to_str().unwrap();
        git(root, &["remote", "add", "fork", address]);
        git(root, &["config", key, "fork"]);

        // `origin` has it already, which is not where it goes.
        let offer = desk.next().push.unwrap();
        assert_eq!((&*offer.remote, &*offer.remote_branch), ("fork", "feature"));
        assert_eq!(offer.address, address);
        assert!(offer.creates);
        assert!(offer.more_commits, "nothing says what the fork has");
        let done = desk.push(&offer.seen).unwrap();

        assert_eq!(done, "Pushed to fork/feature.");
        assert_eq!(
            git(fork.path(), &["rev-parse", "feature"]),
            desk.computer.oid("feature")
        );
        // It goes on following what it did.
        let follows = ["rev-parse", "--abbrev-ref", "feature@{upstream}"];
        assert_eq!(git(desk.root(), &follows), "origin/feature");
        assert_eq!(desk.next(), api::WorkNext::default());

        git(
            desk.root(),
            &["config", key, "https://ada:hunter2@example.invalid/shop"],
        );
        let blocked = desk.next().blocked.unwrap();
        assert!(blocked.contains("isn't one of the project's remotes"));
        assert!(!blocked.contains("hunter2"));
    }
}

/// Nothing there says what the remote has of a branch, so it is asked.
#[test]
fn a_clone_of_a_single_branch_pushes_its_others() {
    let mut desk = Desk::new();
    let only_main = "+refs/heads/main:refs/remotes/origin/main";
    git(desk.root(), &["config", "remote.origin.fetch", only_main]);
    let offer = desk.next().push.unwrap();
    assert!(offer.creates);
    assert_eq!(subjects(&offer.commits), ["Name it", "Count in digits"]);
    desk.push(&offer.seen).unwrap();

    assert_eq!(desk.on_remote("feature"), desk.computer.oid("feature"));
    assert_eq!(desk.next(), api::WorkNext::default(), "it has them now");

    git(
        desk.root(),
        &["commit", "--quiet", "--allow-empty", "-m", "One more"],
    );
    let offer = desk.next().push.unwrap();
    assert!(!offer.creates);
    assert_eq!(subjects(&offer.commits), ["One more"]);

    desk.origin("/nowhere");
    let next = desk.next();
    assert_eq!(next.push, None);
    assert!(next.blocked.unwrap().contains("didn't say"));
}

#[test]
fn a_push_whose_answer_is_lost_may_have_happened() {
    let mut desk = Desk::new();
    let offer = desk.next().push.unwrap();
    desk.lost = true;

    let error = desk.push(&offer.seen).unwrap_err();

    assert_eq!(error.code, api::ErrorCode::OutcomeUnknown);
    // Looking again shows that it did.
    assert_eq!(desk.next().push, None);
    let again = desk.push(&offer.seen).unwrap_err();
    assert!(again.message.starts_with("Nothing was pushed"));
}

#[test]
fn a_push_never_replaces_what_the_remote_has() {
    let mut desk = Desk::new();
    git(
        desk.root(),
        &["push", "--quiet", "--set-upstream", "origin", "feature"],
    );
    git(
        desk.root(),
        &["commit", "--quiet", "--amend", "-m", "Name it better"],
    );

    let next = desk.next();

    assert_eq!(next.push, None);
    let blocked = next.blocked.unwrap();
    assert!(
        blocked.starts_with("origin/feature has commits"),
        "{blocked}"
    );
}

#[test]
fn a_commit_made_since_the_push_was_shown_is_not_pushed() {
    let mut desk = Desk::new();
    let offer = desk.next().push.unwrap();
    git(
        desk.root(),
        &["commit", "--quiet", "--allow-empty", "-m", "Unseen"],
    );

    let refused = desk.push(&offer.seen).unwrap_err();

    assert!(refused.message.contains("changed since you looked"));
    let branches = git(desk.remote.path(), &["branch", "--list", "feature"]);
    assert_eq!(branches, "");
}

#[test]
fn what_a_phone_cannot_finish_is_said() {
    let mut desk = Desk::new();
    let item = desk.computer.item();

    let main = Item {
        branch: Some("main".into()),
        worktree: None,
        ..item.clone()
    };
    git(
        desk.root(),
        &["commit", "--quiet", "--allow-empty", "-m", "More"],
    );
    git(desk.root(), &["branch", "--force", "main", "feature"]);
    let next = desk.next_of(&main);
    assert_eq!(next.push, None);
    assert!(next.blocked.unwrap().contains("lands on"));

    let elsewhere = Item {
        branch: Some("elsewhere".into()),
        worktree: None,
        head: None,
        ..item.clone()
    };
    let next = desk.next_of(&elsewhere);
    assert_eq!(
        next.blocked.as_deref(),
        Some("This branch isn't on the computer.")
    );

    git(desk.root(), &["remote", "rename", "origin", "one"]);
    git(desk.root(), &["remote", "add", "two", "/nowhere"]);
    let next = desk.next();
    assert!(next.blocked.unwrap().contains("several remotes"));

    git(desk.root(), &["switch", "--quiet", "--detach"]);
    let next = desk.next_of(&item);
    assert_eq!(
        next.blocked.as_deref(),
        Some("The worktree is on another branch now.")
    );
    assert_eq!(next.commit, None);
}

/// The phone commits it and leaves the push of the branch work lands on to the
/// computer, which it says only once there is something to push.
#[test]
fn what_was_left_on_the_default_branch_is_committed_and_not_pushed() {
    let mut desk = Desk::new();
    git(desk.root(), &["switch", "--quiet", "main"]);
    desk.computer.write("count", "1\n2\n3\n");
    let main = Item {
        branch: Some("main".into()),
        ..desk.computer.item()
    };

    let next = desk.next_of(&main);

    let offer = next.commit.unwrap();
    assert_eq!(
        (&*offer.branch, names(&offer.files)),
        ("main", vec!["count"])
    );
    assert_eq!((next.push, next.pull_request), (None, None));
    assert_eq!(next.blocked, None);

    let done = desk.act(&main, |item| api::Call::CommitWork {
        item,
        seen: offer.seen,
        message: "Say it".into(),
        staged_only: false,
    });
    assert_eq!(
        done.unwrap().done.unwrap().text,
        "Committed 1 file to main."
    );
    let next = desk.next_of(&main);
    assert_eq!((next.commit, next.push), (None, None));
    assert!(next.blocked.unwrap().contains("lands on"));
}

/// The main checkout stays on a branch that was merged until somebody switches
/// it, and is listed for what was changed there since.
#[test]
fn a_merged_branch_is_neither_pushed_nor_opened_again() {
    // Without the branch on the remote, as GitHub can delete it, and with it.
    for mut desk in [Desk::new(), Desk::on_github()] {
        desk.computer.write("count", "1\n2\n3\n");
        let merged = Item {
            pull_request: Some(work::PullRequest {
                state: PullRequestState::Merged,
                ..pull_request()
            }),
            ..desk.computer.item()
        };

        let next = desk.next_of(&merged);

        assert!(next.commit.is_some());
        assert_eq!(
            (next.push, next.pull_request, next.blocked),
            (None, None, None)
        );
    }
}

#[test]
fn a_commit_is_offered_where_the_push_after_it_cannot_be_read() {
    for unreadable in [Unreadable::PushRemote, Unreadable::PushPreview] {
        let mut desk = Desk::new();
        desk.computer.write("count", "1\n2\n3\n");
        desk.unreadable = Some(unreadable);

        let next = desk.next();

        assert_eq!(names(&next.commit.unwrap().files), ["count"]);
        assert_eq!(next.push, None);
        assert_eq!(
            next.blocked.as_deref(),
            Some("Couldn't see whether this branch can be pushed: git config failed.")
        );
    }
}

#[test]
fn an_unfinished_merge_is_left_to_the_computer() {
    let mut desk = Desk::new();
    let root = desk.root();
    git(root, &["switch", "--quiet", "-c", "other", "main"]);
    git(
        root,
        &["commit", "--quiet", "--allow-empty", "-m", "Elsewhere"],
    );
    git(root, &["switch", "--quiet", "feature"]);
    git(
        root,
        &["merge", "--quiet", "--no-commit", "--no-ff", "other"],
    );

    let next = desk.next();

    assert!(next.blocked.unwrap().starts_with("A merge is unfinished"));
    assert_eq!((next.commit, next.push), (None, None));
}

#[test]
fn a_pull_request_is_opened_as_it_was_shown() {
    let mut desk = Desk::on_github();

    let next = desk.next();
    let offer = next.pull_request.unwrap();

    assert_eq!(next.blocked, None);
    assert_eq!(offer.repository, "github.com/acme/shop");
    assert_eq!((&*offer.base, &*offer.head), ("main", "feature"));
    assert_eq!(offer.title, "Count in digits");
    assert_eq!(offer.body, "- Count in digits\n- Name it");

    let done = desk.open(&offer.seen).unwrap();

    assert_eq!(done.text, "Opened pull request #9.");
    assert_eq!(
        done.url.as_deref(),
        Some("https://github.com/acme/shop/pull/9")
    );
    let created = desk.created.pop().unwrap();
    assert_eq!(created.title, "Digits");
    assert_eq!(created.body, "All of them.");
    assert!(created.draft);
    assert_eq!((&*created.base, &*created.head), ("main", "feature"));
}

#[test]
fn a_pull_request_that_already_exists_is_linked() {
    let mut desk = Desk::on_github();
    let offer = desk.next().pull_request.unwrap();
    desk.refusal = Some(
        "a pull request for branch \"feature\" into branch \"main\" already exists:\nhttps://github.com/acme/shop/pull/8\n",
    );

    let refused = desk.open(&offer.seen).unwrap_err();

    assert_eq!(
        refused.message,
        "The pull request wasn't opened: This branch already has an open pull request: \
         https://github.com/acme/shop/pull/8"
    );
}

#[test]
fn a_pull_request_that_would_leave_a_commit_out_is_refused() {
    let mut desk = Desk::on_github();
    let offer = desk.next().pull_request.unwrap();
    git(
        desk.root(),
        &["commit", "--quiet", "--allow-empty", "-m", "Unpushed"],
    );

    let refused = desk.open(&offer.seen).unwrap_err();

    assert!(refused.message.contains("changed since you looked"));
    assert!(desk.created.is_empty());
}

#[test]
fn a_branch_has_one_open_pull_request() {
    let mut desk = Desk::on_github();
    let open: PullRequest = serde_json::from_value(serde_json::json!({
        "number": 8, "title": "Digits", "state": "OPEN", "headRefName": "feature",
        "headRepositoryOwner": {"login": "acme"}, "baseRefName": "main",
        "updatedAt": "2026-10-21T00:00:30Z", "url": "https://github.com/acme/shop/pull/8"
    }))
    .unwrap();
    if let GitHubAvailability::Ready { pull_requests, .. } = &mut desk.github {
        pull_requests.push((open, Vec::new()));
    }
    let next = desk.next();
    assert_eq!(next.pull_request, None);
    assert!(next.blocked.unwrap().contains("#8"));
}

#[test]
fn a_fork_is_named_by_its_owner() {
    let mut desk = Desk::on_github();
    desk.origin("git@github.com:ada/shop.git");
    let offer = desk.next().pull_request.unwrap();
    assert_eq!(offer.repository, "github.com/acme/shop");
    assert_eq!(offer.head, "ada:feature");

    desk.origin("git@gitlab.com:ada/shop.git");
    assert!(desk.next().blocked.unwrap().contains("github.com can't"));
}

#[test]
fn a_remotes_credentials_are_not_shown() {
    for (url, shown) in [
        (
            "https://ada:hunter2@github.com/acme/shop.git",
            "github.com/acme/shop",
        ),
        (
            "https://ada:hunter2@git.example.com:8443/a/b/c",
            "git.example.com:8443/a/b/c",
        ),
        (
            "https://git.example.com/a/b/c?token=hunter2#x",
            "git.example.com/a/b/c",
        ),
        ("ada@git.example.com:a/b/c.git", "git.example.com:a/b/c.git"),
        ("/srv/git/shop.git", "/srv/git/shop.git"),
    ] {
        assert_eq!(shown_address(url), shown);
    }
}

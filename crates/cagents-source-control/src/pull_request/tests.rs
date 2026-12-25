use super::*;
use cagents::repository::{
    PushTarget,
    test_fixture::git::{git, git_output, service},
};
use std::{cell::Cell, fs, path::Path};

const REPOSITORY: &str = "https://github.com/o/r";
/// Why the default branch isn't pushed.
const LANDS: &str = "it is the branch work lands on. Put your commits on a branch of their own \
    first: choose New worktree from this branch… in the worktree's menu";

/// A clone of a bare remote whose `main` has one commit. `origin` is written
/// as a repository of GitHub's, and stands for the bare one in `online`.
struct Fixture {
    _directory: tempfile::TempDir,
    remote: PathBuf,
    /// Someone else's clone.
    source: PathBuf,
    work: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git(root, &["init", "--bare", "-b", "main", "remote.git"]);
        git(root, &["clone", "remote.git", "source"]);
        let source = root.join("source");
        git(&source, &["checkout", "-B", "main"]);
        commit(&source, "first");
        git(&source, &["push", "--set-upstream", "origin", "main"]);
        git(root, &["clone", "remote.git", "work"]);
        let fixture = Self {
            remote: root.join("remote.git"),
            work: root.join("work"),
            source,
            _directory: directory,
        };
        fixture.address("origin", REPOSITORY);
        fixture
    }

    /// A new branch `topic` from `origin/main`, with `commits`.
    fn topic(commits: &[&str]) -> Self {
        let fixture = Self::new();
        fixture.git(&["checkout", "--no-track", "-b", "topic", "origin/main"]);
        for name in commits {
            commit(&fixture.work, name);
        }
        fixture
    }

    fn git(&self, arguments: &[&str]) {
        git(&self.work, arguments);
    }

    fn address(&self, remote: &str, address: &str) {
        self.git(&["config", &format!("remote.{remote}.url"), address]);
    }

    fn remote(&self) -> &str {
        self.remote.to_str().unwrap()
    }

    /// Runs a command that reaches the bare repository as `origin`.
    fn online(&self, arguments: &[&str]) {
        self.address("origin", self.remote());
        self.git(arguments);
        self.address("origin", REPOSITORY);
    }

    fn read(&self, name: &str) -> PullRequestBranch {
        self.read_as(name, false, None)
    }

    /// `preview` answers in place of a remote on the network, which nothing
    /// here asks for its default branch.
    fn read_as(&self, name: &str, gone: bool, preview: Option<&PushPreview>) -> PullRequestBranch {
        read_pull_request_branch(
            self.work.clone(),
            name,
            &GitHubRepoKey::new("github.com", None, "o", "r").unwrap(),
            gone,
            &CancellationToken::new(),
            |request, cancellation| match (request, preview) {
                (RepositoryRequest::PushPreview { .. }, Some(preview)) => {
                    Ok(RepositoryReply::PushPreview(preview.clone()))
                }
                (
                    RepositoryRequest::PushPreview {
                        request, commit, ..
                    },
                    None,
                ) => ask(
                    RepositoryRequest::PushPreview {
                        request,
                        commit,
                        default_branch: false,
                    },
                    cancellation,
                ),
                (request, _) => ask(request, cancellation),
            },
        )
        .unwrap()
    }

    /// Reads `name` where the repository says that `default` is its default.
    fn read_where(&self, name: &str, default: &str) -> PullRequestBranch {
        let preview = PushPreview {
            address: Some(REPOSITORY.into()),
            elsewhere: false,
            branch: RemoteBranch::Tracked,
            default_branch: Some(default.into()),
            unpushed_submodules: Vec::new(),
        };
        self.read_as(name, false, Some(&preview))
    }

    /// What `push` does where `origin` is the bare repository.
    fn publish(&self, mut push: BranchPush) -> Result<(), NotPublished> {
        self.address("origin", self.remote());
        push.address = self.remote().to_owned();
        let published = publish_branch(push, &CancellationToken::new(), ask);
        self.address("origin", REPOSITORY);
        published
    }

    /// The commit the bare repository has `name` at.
    fn published(&self, name: &str) -> Option<String> {
        let listed = git_output(&self.work, &["ls-remote", self.remote(), name]);
        let listed = String::from_utf8(listed).unwrap();
        listed.split_whitespace().next().map(str::to_owned)
    }

    fn head(&self) -> String {
        let head = git_output(&self.work, &["rev-parse", "HEAD"]);
        String::from_utf8(head).unwrap().trim().to_owned()
    }

    fn assert_kept(&self, name: &str, why: &str) {
        let found = self.read(name);
        assert_eq!(found.sends, Sends::Nothing);
        assert_eq!(
            found.line,
            Some(format!("This doesn't publish {name}: {why}."))
        );
    }
}

fn ask(
    request: RepositoryRequest,
    cancellation: &CancellationToken,
) -> Result<RepositoryReply, String> {
    crate::run(request, &service(), None, cancellation).map_err(|error| error.to_string())
}

fn commit(worktree: &Path, name: &str) {
    fs::write(worktree.join(name), name).unwrap();
    git(worktree, &["add", name]);
    git(worktree, &["commit", "-m", name]);
}

fn published(found: PullRequestBranch) -> BranchPush {
    match found.sends {
        Sends::Publish(push) => push,
        other => panic!("not published: {other:?}"),
    }
}

fn pushed(found: PullRequestBranch) -> BranchPush {
    match found.sends {
        Sends::More(push) => push,
        other => panic!("not pushed: {other:?}"),
    }
}

#[test]
fn a_branch_github_lacks_is_published_as_it_was_shown() {
    let fixture = Fixture::topic(&["one", "two", "three"]);
    let found = fixture.read("topic");
    assert_eq!(
        found.line.as_deref(),
        Some("topic isn't on GitHub yet. This publishes its 3 commits to o/r first.")
    );
    assert_eq!(
        (
            found.head.as_str(),
            found.base.as_str(),
            found.title.as_str()
        ),
        ("topic", "main", "one")
    );
    assert_eq!(found.body, "- one\n- two\n- three");
    assert_eq!(
        found.uncounted.as_deref(),
        Some("topic isn't on GitHub yet. This publishes it to o/r first."),
        "another base would have another count"
    );
    let push = published(found);
    assert_eq!(push.commit.as_str(), fixture.head());
    assert_eq!(push.address, REPOSITORY);

    assert_eq!(fixture.publish(push), Ok(()));
    assert_eq!(fixture.published("refs/heads/topic"), Some(fixture.head()));
    let found = fixture.read("topic");
    assert_eq!(found.sends, Sends::Nothing);
    assert_eq!(found.line, None, "nothing is left to say");
    commit(&fixture.work, "four");
    let push = pushed(fixture.read("topic"));
    assert_eq!(push.commit.as_str(), fixture.head(), "until the next one");
    // GitHub says it lacks the branch, whatever is noted here.
    let gone = fixture.read_as("topic", true, None);
    assert_eq!(published(gone).commit.as_str(), fixture.head());
}

#[test]
fn newer_commits_are_pushed_and_what_was_merged_in_is_not_counted() {
    let fixture = Fixture::topic(&["one"]);
    fixture.online(&["push", "--set-upstream", "origin", "topic"]);
    commit(&fixture.work, "two");
    commit(&fixture.work, "three");
    let line = "GitHub doesn't have the newest commits of topic. This pushes 2 commits to o/r \
                first.";
    let found = fixture.read("topic");
    assert_eq!(found.line.as_deref(), Some(line));

    for name in ["a", "b", "c", "d", "e"] {
        commit(&fixture.source, name);
    }
    git(&fixture.source, &["push"]);
    fixture.online(&["fetch", "origin"]);
    fixture.git(&["merge", "--no-edit", "origin/main"]);
    let found = fixture.read("topic");
    assert_eq!(found.line.as_deref(), Some(line));
    assert_eq!(fixture.publish(pushed(found)), Ok(()));
    assert_eq!(fixture.published("refs/heads/topic"), Some(fixture.head()));
}

#[test]
fn a_branch_work_lands_on_is_never_pushed() {
    let fixture = Fixture::new();
    commit(&fixture.work, "ahead");
    fixture.assert_kept("main", LANDS);

    // `main` stays kept where another branch is the default.
    fixture.git(&["checkout", "--no-track", "-b", "develop", "origin/main"]);
    fixture.online(&["push", "--set-upstream", "origin", "develop"]);
    fixture.git(&["remote", "set-head", "origin", "develop"]);
    commit(&fixture.work, "develops");
    fixture.assert_kept("develop", LANDS);
    fixture.git(&["checkout", "main"]);
    fixture.assert_kept("main", LANDS);

    // The same repository by another name, of which less is known.
    fixture.git(&["checkout", "develop"]);
    fixture.git(&["remote", "add", "mirror", "git@github.com:o/r.git"]);
    fixture.git(&["config", "remote.pushDefault", "mirror"]);
    fixture.assert_kept("develop", LANDS);
}

/// GitHub names a renamed or transferred repository by its new name, and
/// still takes what is pushed to the address it had.
#[test]
fn a_renamed_repository_s_own_branches_are_never_pushed() {
    let fixture = Fixture::new();
    commit(&fixture.work, "ahead");
    fixture.git(&["checkout", "--no-track", "-b", "develop", "origin/main"]);
    fixture.online(&["push", "--set-upstream", "origin", "develop"]);
    fixture.git(&["remote", "set-head", "origin", "develop"]);
    commit(&fixture.work, "develops");
    let assert_kept = |old: &str, why: &str| {
        fixture.address("origin", &format!("https://github.com/{old}"));
        for name in ["main", "develop"] {
            fixture.git(&["checkout", name]);
            fixture.assert_kept(name, why);
        }
    };
    for old in ["o/old", "me/r"] {
        assert_kept(old, LANDS);
    }
    // With both names here, the old one looks like a fork.
    fixture.git(&["remote", "add", "renamed", REPOSITORY]);
    for old in ["o/old", "me/r"] {
        let why = format!("work may land on it. If {old} is your fork, push it in Changes first");
        assert_kept(old, &why);
    }
}

#[test]
fn the_only_remote_is_the_repository_unless_a_fork_s_parent_was_chosen() {
    let fixture = Fixture::topic(&["one"]);
    fixture.address("origin", "https://github.com/me/r");
    let line = "topic isn't on GitHub yet. This publishes its 1 commit to me/r first.";
    let assert_head = |head: &str| {
        let found = fixture.read("topic");
        assert_eq!(found.head, head);
        assert_eq!(found.line.as_deref(), Some(line));
        published(found);
    };
    assert_head("topic");
    // As `gh repo set-default` notes it.
    fixture.git(&["config", "remote.origin.gh-resolved", "base"]);
    assert_head("topic");
    fixture.git(&["config", "remote.origin.gh-resolved", "o/r"]);
    assert_head("me:topic");
}

#[test]
fn an_address_git_makes_into_an_ssh_alias_is_the_same_repository() {
    let fixture = Fixture::topic(&["one"]);
    fixture.git(&[
        "config",
        "url.git@github-work:.insteadOf",
        "https://github.com/",
    ]);
    let found = fixture.read("topic");
    assert_eq!(found.head, "topic");
    assert_eq!(
        found.line.as_deref(),
        Some("topic isn't on GitHub yet. This publishes its 1 commit to o/r first.")
    );
    assert_eq!(published(found).address, "git@github-work:o/r");
    fixture.git(&["checkout", "main"]);
    commit(&fixture.work, "ahead");
    fixture.assert_kept("main", LANDS);

    // An alias it only pushes to may be any host.
    let preview = PushPreview {
        address: Some("git@github-work:o/r".into()),
        elsewhere: true,
        branch: RemoteBranch::Absent,
        default_branch: None,
        unpushed_submodules: Vec::new(),
    };
    fixture.git(&["checkout", "topic"]);
    assert_eq!(
        fixture
            .read_as("topic", false, Some(&preview))
            .line
            .as_deref(),
        Some("This doesn't publish topic: origin isn't on github.com.")
    );
}

#[test]
fn a_branch_that_may_be_the_default_is_not_pushed() {
    let fixture = Fixture::new();
    fixture.git(&["checkout", "--no-track", "-b", "trunk", "origin/main"]);
    fixture.online(&["push", "--set-upstream", "origin", "trunk"]);
    fixture.git(&["remote", "set-head", "origin", "--delete"]);
    commit(&fixture.work, "ahead");
    fixture.assert_kept(
        "trunk",
        "cagents can't tell whether it is the branch work lands on. Push it in Changes first",
    );
}

#[test]
fn a_default_only_another_remote_has_is_not_published() {
    let fixture = Fixture::new();
    fixture.git(&["checkout", "--no-track", "-b", "trunk", "origin/main"]);
    fixture.online(&["push", "--set-upstream", "origin", "trunk"]);
    fixture.git(&["remote", "set-head", "origin", "--delete"]);
    fixture.git(&["remote", "add", "fork", "https://github.com/me/r"]);
    fixture.git(&["config", "remote.pushDefault", "fork"]);
    commit(&fixture.work, "ahead");
    // It follows origin/trunk, so that is where Changes would push it.
    fixture.assert_kept(
        "trunk",
        "cagents can't tell whether it is the branch work lands on. Push it to me/r in a \
         terminal first",
    );

    // No remote has this one, so it is nobody's default.
    fixture.git(&["checkout", "--no-track", "-b", "topic", "origin/main"]);
    commit(&fixture.work, "one");
    published(fixture.read("topic"));

    // One that origin has too goes once the default is known.
    fixture.online(&["push", "origin", "topic"]);
    commit(&fixture.work, "two");
    assert_eq!(fixture.read("topic").sends, Sends::Nothing);
    fixture.git(&["remote", "set-head", "origin", "trunk"]);
    published(fixture.read("topic"));
}

#[test]
fn a_main_that_git_pushes_to_a_fork_is_not_sent_to_changes() {
    let fixture = Fixture::new();
    fixture.git(&["remote", "add", "fork", "https://github.com/me/r"]);
    fixture.git(&["config", "remote.pushDefault", "fork"]);
    commit(&fixture.work, "ahead");
    // It follows origin/main, which Changes would push to.
    fixture.assert_kept(
        "main",
        "work may land on it. If me/r is your fork, push it to me/r in a terminal first",
    );
    // It follows none, and Changes would publish that to origin.
    fixture.git(&["branch", "--unset-upstream"]);
    fixture.assert_kept(
        "main",
        "work may land on it. If me/r is your fork, push it to me/r in a terminal first",
    );
}

#[test]
fn a_fork_is_published_to_and_the_base_is_its_parent_s() {
    let fixture = Fixture::new();
    fixture.git(&["remote", "add", "upstream", fixture.remote()]);
    fixture.git(&["fetch", "upstream"]);
    fixture.address("upstream", REPOSITORY);
    fixture.address("origin", "https://github.com/me/r");
    commit(&fixture.work, "ahead");
    fixture.assert_kept(
        "main",
        "work may land on it. If me/r is your fork, push it in Changes first",
    );
    // Once it was, it is as good as any other.
    fixture.online(&["push", "origin", "main"]);
    fixture.address("origin", "https://github.com/me/r");
    let found = fixture.read("main");
    assert_eq!(
        (found.head.as_str(), found.base.as_str()),
        ("me:main", "main")
    );
    assert_eq!((found.sends, found.line), (Sends::Nothing, None));

    fixture.git(&["checkout", "--no-track", "-b", "topic", "upstream/main"]);
    commit(&fixture.work, "one");
    let found = fixture.read("topic");
    assert_eq!(
        (found.head.as_str(), found.base.as_str()),
        ("me:topic", "main")
    );
    assert_eq!(
        found.line.as_deref(),
        Some("topic isn't on GitHub yet. This publishes its 1 commit to me/r first.")
    );
    published(found);
}

#[test]
fn a_fork_that_was_not_fetched_yet_is_published_to() {
    let fixture = Fixture::topic(&["one"]);
    fixture.git(&["remote", "add", "fork", "https://github.com/me/r"]);
    fixture.git(&["config", "remote.pushDefault", "fork"]);
    let found = fixture.read("topic");
    assert_eq!(found.head, "me:topic");
    published(found);
}

#[test]
fn a_fork_that_is_only_pushed_to_is_named_too() {
    let fixture = Fixture::topic(&["one"]);
    let preview = PushPreview {
        address: Some("git@github.com:me/r.git".into()),
        elsewhere: true,
        branch: RemoteBranch::Absent,
        default_branch: None,
        unpushed_submodules: Vec::new(),
    };
    let found = fixture.read_as("topic", false, Some(&preview));
    assert_eq!(
        (found.head.as_str(), found.base.as_str()),
        ("me:topic", "main")
    );
    published(found);

    let silent = PushPreview {
        branch: RemoteBranch::Unanswered,
        ..preview
    };
    let found = fixture.read_as("topic", false, Some(&silent));
    assert!(found.unanswered);
    assert_eq!(found.sends, Sends::Nothing);
    assert_eq!(
        found.line.as_deref(),
        Some("This doesn't publish topic: origin didn't say whether it has this branch.")
    );
}

#[test]
fn another_branch_s_commits_that_go_along_are_said() {
    let fixture = Fixture::new();
    fixture.git(&["checkout", "--no-track", "-b", "feature-a", "origin/main"]);
    commit(&fixture.work, "a");
    fixture.git(&["checkout", "-b", "topic"]);
    fixture.git(&[
        "config",
        "branch.topic.cagents-base",
        "refs/heads/feature-a",
    ]);
    let line = |commits: &str| {
        Some(format!(
            "topic isn't on GitHub yet. This publishes its {commits} to o/r first. That \
             includes commits from feature-a that aren't on GitHub."
        ))
    };
    let found = fixture.read("topic");
    assert_eq!(found.base, "main");
    assert_eq!(found.line, line("1 commit"), "it has none of its own");
    commit(&fixture.work, "one");
    assert_eq!(fixture.read("topic").line, line("2 commits"));
    // Git alone notes nowhere what a branch was started from.
    fixture.git(&["config", "--unset", "branch.topic.cagents-base"]);
    assert_eq!(fixture.read("topic").line, line("2 commits"));

    // Once it is on GitHub itself, it is what the work goes into.
    fixture.git(&[
        "config",
        "branch.topic.cagents-base",
        "refs/heads/feature-a",
    ]);
    fixture.online(&["push", "origin", "feature-a"]);
    let found = fixture.read("topic");
    assert_eq!(found.base, "feature-a");
    assert_eq!(
        found.line.as_deref(),
        Some("topic isn't on GitHub yet. This publishes its 1 commit to o/r first.")
    );
}

#[test]
fn a_branch_that_follows_one_of_another_name_is_left_alone() {
    let fixture = Fixture::new();
    fixture.git(&["checkout", "--no-track", "-b", "bugfix-1", "origin/main"]);
    commit(&fixture.work, "fix");
    fixture.online(&["push", "origin", "bugfix-1"]);
    fixture.git(&["checkout", "--track", "-b", "topic", "origin/bugfix-1"]);
    commit(&fixture.work, "one");
    fixture.assert_kept(
        "topic",
        "it follows origin/bugfix-1. If that is its name on GitHub, use bugfix-1 as the head \
         branch. If not, publish it in a terminal first",
    );

    fixture.git(&[
        "config",
        "branch.topic.cagents-base",
        "refs/remotes/origin/bugfix-1",
    ]);
    let found = fixture.read("topic");
    assert_eq!(found.base, "bugfix-1");
    published(found);
}

#[test]
fn commits_github_has_and_this_checkout_lacks_are_said() {
    let fixture = Fixture::topic(&["one", "two"]);
    fixture.online(&["push", "--set-upstream", "origin", "topic"]);
    fixture.git(&["reset", "--hard", "HEAD~1"]);
    let found = fixture.read("topic");
    assert_eq!(found.sends, Sends::Nothing);
    assert_eq!(
        found.line.as_deref(),
        Some("GitHub has newer commits of topic. The pull request will include them.")
    );

    // Someone else's commit there, and another here.
    let fixture = Fixture::topic(&["one"]);
    fixture.online(&["push", "--set-upstream", "origin", "topic"]);
    git(&fixture.source, &["fetch"]);
    git(&fixture.source, &["checkout", "topic"]);
    commit(&fixture.source, "theirs");
    git(&fixture.source, &["push", "origin", "topic"]);
    fixture.online(&["fetch", "origin"]);
    commit(&fixture.work, "two");
    fixture.assert_kept(
        "topic",
        "o/r has commits of it that aren't here, and the pull request is made from those. To \
         send yours, pull in Changes first",
    );
}

#[test]
fn a_branch_that_replaced_what_it_pushed_isn_t_told_to_pull() {
    let fixture = Fixture::topic(&["one"]);
    fixture.online(&["push", "--set-upstream", "origin", "topic"]);
    fixture.git(&["commit", "--amend", "-m", "amended"]);
    let why = |replace: &str| {
        format!(
            "o/r still has commits that topic replaced, as an amend or rebase does, and the pull \
             request is made from those. Pulling would bring them back. {replace}"
        )
    };
    let there = || {
        let oid = git_output(&fixture.work, &["rev-parse", "origin/topic"]);
        String::from_utf8(oid).unwrap().trim().to_owned()
    };
    let replaced = there();
    let command = |oid: &str| {
        format!(
            "git push --force-with-lease=topic:{} origin topic:topic",
            &oid[..12]
        )
    };
    fixture.assert_kept(
        "topic",
        &why(&format!(
            "In a terminal, “{}” sends yours and deletes those there, whoever made them",
            command(&replaced)
        )),
    );

    // Without an upstream nothing here says whose they are.
    fixture.git(&["branch", "--unset-upstream"]);
    fixture.assert_kept(
        "topic",
        "o/r has commits of it that aren't here, and the pull request is made from those. To \
         send yours, bring those in or replace them in a terminal first",
    );
    fixture.git(&["branch", "--set-upstream-to", "origin/topic"]);

    git(&fixture.source, &["fetch"]);
    git(&fixture.source, &["checkout", "topic"]);
    commit(&fixture.source, "theirs");
    git(&fixture.source, &["push", "origin", "topic"]);
    fixture.online(&["fetch", "origin"]);
    fixture.assert_kept(
        "topic",
        &why(&format!(
            "It also has commits from elsewhere. In a terminal, cherry-pick those unless you have \
             already, then run “{}”",
            command(&there())
        )),
    );

    // The numbers count to what was fetched, not to what the remote says now.
    let preview = PushPreview {
        address: Some(REPOSITORY.into()),
        elsewhere: false,
        branch: RemoteBranch::At(Oid::parse(replaced).unwrap()),
        default_branch: None,
        unpushed_submodules: Vec::new(),
    };
    let found = fixture.read_as("topic", false, Some(&preview));
    assert_eq!(found.sends, Sends::Nothing);
    let line = found.line.unwrap();
    assert!(
        line.ends_with("unless you have already, then replace what o/r has."),
        "{line}"
    );
}

#[test]
fn a_main_that_is_only_behind_has_nothing_to_move() {
    let fixture = Fixture::new();
    commit(&fixture.source, "theirs");
    git(&fixture.source, &["push"]);
    fixture.online(&["fetch", "origin"]);
    let found = fixture.read("main");
    assert_eq!(found.sends, Sends::Blocked);
    assert_eq!(found.base, "main");
    assert_eq!(
        found.line.as_deref(),
        Some("GitHub has newer commits of main, and it has none of its own to propose.")
    );
    commit(&fixture.work, "ours");
    fixture.assert_kept("main", LANDS);
}

/// A repository that was started here and pushed notes no default branch.
#[test]
fn a_default_branch_only_the_repository_says_is_known() {
    let fixture = Fixture::new();
    fixture.git(&["remote", "set-head", "origin", "--delete"]);
    fixture.git(&["checkout", "--no-track", "-b", "trunk", "origin/main"]);
    fixture.online(&["push", "--set-upstream", "origin", "trunk"]);
    fixture.git(&["checkout", "--no-track", "-b", "topic", "origin/trunk"]);
    commit(&fixture.work, "one");
    fixture.online(&["push", "--set-upstream", "origin", "topic"]);
    commit(&fixture.work, "two");
    let found = fixture.read_where("topic", "trunk");
    assert_eq!(found.base, "trunk");
    pushed(found);

    fixture.git(&["checkout", "trunk"]);
    commit(&fixture.work, "ahead");
    let found = fixture.read_where("trunk", "trunk");
    assert_eq!(found.sends, Sends::Nothing);
    assert_eq!(
        found.line,
        Some(format!("This doesn't publish trunk: {LANDS}."))
    );
}

#[test]
fn a_default_that_was_never_fetched_is_not_published() {
    let fixture = Fixture::new();
    fixture.online(&["push", "origin", "main:side"]);
    fixture.git(&["remote", "set-head", "origin", "--delete"]);
    fixture.git(&["update-ref", "-d", "refs/remotes/origin/main"]);
    fixture.git(&["checkout", "-b", "trunk"]);
    commit(&fixture.work, "ahead");
    fixture.assert_kept(
        "trunk",
        "cagents can't tell whether it is the branch work lands on. Push it to o/r in a terminal \
         first",
    );
    // It is a branch like any other once the repository says so.
    published(fixture.read_where("trunk", "main"));
}

#[test]
fn a_repository_is_asked_for_its_default_branch() {
    let fixture = Fixture::topic(&["one"]);
    fixture.address("origin", fixture.remote());
    let branch = ValidatedBranchName::parse("topic").unwrap();
    let said = |default_branch| {
        let request = RepositoryRequest::PushPreview {
            request: PushRequest {
                worktree: fixture.work.clone(),
                branch: branch.clone(),
                target: PushTarget::SetUpstream {
                    remote: "origin".into(),
                    remote_branch: branch.clone(),
                },
            },
            commit: Oid::parse_object(fixture.head()).unwrap(),
            default_branch,
        };
        ask(request, &CancellationToken::new())
            .and_then(RepositoryReply::into_push_preview)
            .unwrap()
            .default_branch
    };
    assert_eq!(said(true).as_deref(), Some("main"));
    assert_eq!(said(false), None);

    let empty = fixture.remote.with_file_name("empty.git");
    git(&fixture.work, &["init", "--bare", empty.to_str().unwrap()]);
    fixture.address("origin", empty.to_str().unwrap());
    assert_eq!(said(true), None);
}

#[test]
fn a_remote_that_can_t_be_published_to_is_said() {
    let fixture = Fixture::topic(&["one"]);
    fixture.address("origin", "https://gitlab.com/o/r");
    fixture.assert_kept("topic", "origin isn't on github.com");
    fixture.address("origin", REPOSITORY);

    fixture.git(&["remote", "set-head", "origin", "--delete"]);
    fixture.git(&["update-ref", "-d", "refs/remotes/origin/main"]);
    fixture.assert_kept(
        "topic",
        "no branch of o/r is known here. Publish its main branch from Changes first, or fetch",
    );

    fixture.git(&[
        "config",
        "--add",
        "remote.origin.url",
        "https://github.com/o/s",
    ]);
    fixture.assert_kept("topic", "origin doesn't push to one address");
}

#[test]
fn a_worktree_that_isn_t_on_the_branch_publishes_nothing() {
    let fixture = Fixture::topic(&["one", "two"]);
    let service = service();
    // The variable comes before `sequence.editor`, so it is what is set.
    let rebase = service
        .git_read(&fixture.work, ["rebase", "--quiet", "-i", "HEAD~2"])
        .env("GIT_SEQUENCE_EDITOR", "sed -i -e 1s/^pick/edit/");
    service
        .run_checked(&rebase, &CancellationToken::new())
        .unwrap();
    fixture.assert_kept("topic", "a rebase is under way. Finish it first");
    fixture.git(&["rebase", "--abort"]);
    fixture.git(&["checkout", "main"]);
    fixture.assert_kept(
        "topic",
        "the worktree isn't on it any more. Close this and open it again",
    );
}

#[test]
fn a_branch_with_nothing_to_propose_is_blocked() {
    let fixture = Fixture::topic(&[]);
    let found = fixture.read("topic");
    assert_eq!(found.sends, Sends::Blocked);
    assert_eq!(
        found.line.as_deref(),
        Some("topic has no commits that main doesn't have. Commit your changes first.")
    );
    fixture.git(&["checkout", "--orphan", "fresh"]);
    let found = fixture.read("fresh");
    assert_eq!(found.sends, Sends::Blocked);
    assert_eq!(
        found.line.as_deref(),
        Some("fresh has no commits yet. Commit your changes first.")
    );
}

#[test]
fn only_what_was_shown_is_pushed_and_only_to_where_that_was_shown() {
    let fixture = Fixture::topic(&["one"]);
    let push = published(fixture.read("topic"));
    // The remote stands for the bare repository now, which wasn't shown.
    fixture.address("origin", fixture.remote());
    let elsewhere = publish_branch(push.clone(), &CancellationToken::new(), ask);
    fixture.address("origin", REPOSITORY);
    let rejected = |reason: &str| {
        Err(NotPublished::Refused(Box::new(MutationFailure::Rejected {
            reason: reason.to_owned(),
        })))
    };
    assert_eq!(
        elsewhere,
        rejected("origin pushes to another address than the one shown")
    );

    commit(&fixture.work, "two");
    assert_eq!(
        fixture.publish(push),
        rejected("topic has other commits than the ones shown")
    );
    assert_eq!(fixture.published("refs/heads/topic"), None);

    fixture.git(&["config", "push.followTags", "true"]);
    fixture.git(&["tag", "-a", "-m", "mine", "private"]);
    let push = published(fixture.read("topic"));
    assert_eq!(fixture.publish(push), Ok(()));
    assert_eq!(fixture.published("refs/heads/topic"), Some(fixture.head()));
    assert_eq!(fixture.published("refs/tags/private"), None);
}

#[test]
fn a_branch_someone_else_published_meanwhile_is_not_replaced() {
    let fixture = Fixture::topic(&["one"]);
    let push = published(fixture.read("topic"));
    git(&fixture.source, &["checkout", "-b", "topic"]);
    commit(&fixture.source, "theirs");
    git(&fixture.source, &["push", "origin", "topic"]);
    let theirs = fixture.published("refs/heads/topic");
    assert!(theirs.is_some());

    let refused = fixture.publish(push);
    assert!(
        matches!(refused, Err(NotPublished::Refused(_))),
        "{refused:?}"
    );
    assert_eq!(fixture.published("refs/heads/topic"), theirs);
    fixture.assert_kept(
        "topic",
        "o/r has commits of it that aren't here, and the pull request is made from those. To \
         send yours, bring those in or replace them in a terminal first",
    );
}

#[test]
fn a_push_whose_outcome_is_unknown_is_not_repeated() {
    let fixture = Fixture::topic(&["one"]);
    let push = published(fixture.read("topic"));
    let pushes = Cell::new(0);
    let published = publish_branch(push, &CancellationToken::new(), |request, cancellation| {
        if matches!(request, RepositoryRequest::PushCommit { .. }) {
            pushes.set(pushes.get() + 1);
            return Err("the connection was lost".into());
        }
        ask(request, cancellation)
    });
    assert_eq!(
        published,
        Err(NotPublished::Unknown {
            cause: "the connection was lost".into(),
            timed_out: false,
        })
    );
    assert_eq!(pushes.get(), 1);
}

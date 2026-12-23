use cagents::work::{CheckOutcome, show::Place};

use super::*;

const HEAD: &str = "4505df5630b8da70ceb3767bfa5e7f79fc2de489";

fn login() -> Shown {
    Shown {
        project: Some(Place {
            repository: "/work/app/.git".into(),
            name: "app".into(),
            root: Some("/work/app".into()),
        }),
        branch: Some("fix/login".into()),
        worktree: Some("/work/app/.worktrees/login".into()),
        pull_request: Some(PullRequest {
            title: Some("Fix the login page".into()),
            url: Some("https://github.com/acme/app/pull/7".into()),
            head: Some(HEAD.into()),
            into: Some("main".into()),
            state: Some(PullRequestState::Open),
            checks: Some(CheckOutcome::Pending),
            ..PullRequest::numbered(7)
        }),
        ..Shown::default()
    }
}

/// The same branch before anybody opened a pull request for it.
fn unopened() -> Shown {
    Shown {
        pull_request: None,
        unopened: Some(Unopened {
            head: HEAD.into(),
            into: "main".into(),
            repository: GitHubRepoKey::new("github.com", None, "acme", "app").ok(),
            pushed_to: GitHubRepoKey::new("github.com", None, "acme", "app").ok(),
            commits: 3,
            uncommitted: 2,
        }),
        ..login()
    }
}

fn no_pull_request(shown: &Shown) -> String {
    open_pull_request(shown, "cagents").unwrap_err().message
}

fn no_branch(shown: &Shown) -> String {
    without_pull_request(shown, "cagents").unwrap_err().message
}

#[test]
fn without_the_commit_a_pull_request_is_only_shown() {
    let shown = login();
    let pull = open_pull_request(&shown, "cagents").unwrap();
    let looked = preview("work.land", &pull, ("the command", "merges exactly this"));
    assert_eq!(
        looked.human,
        "\
#7 Fix the login page
open, checks pending; at 4505df5630b8, into main
https://github.com/acme/app/pull/7

Nothing was changed yet.
hint: `the command` merges exactly this"
    );
    assert_eq!(looked.data["done"], false);
    assert_eq!(looked.data["pull_request"]["head"], HEAD);
}

#[test]
fn without_the_commit_a_branch_is_shown_with_what_would_be_opened() {
    let shown = unopened();
    let without = without_pull_request(&shown, "cagents").unwrap();
    let looked = preview_branch(&without, "cagents");
    assert_eq!(
        looked.human,
        "\
fix/login
no open pull request; 3 commits, at 4505df5630b8, into main of acme/app
2 changed paths aren't committed and would be left out

Nothing was changed yet.
hint: `cagents work open-pr fix/login --project /work/app --head 4505df5630b8 --into main` pushes this commit and opens a pull request"
    );
    assert_eq!(looked.data["done"], false);
    assert_eq!(looked.data["unopened"]["head"], HEAD);

    let to = |pushed_to: Option<GitHubRepoKey>| {
        let mut shown = unopened();
        shown.unopened.as_mut().unwrap().pushed_to = pushed_to;
        shown
    };
    let shown = to(GitHubRepoKey::new("github.com", None, "me", "app").ok());
    let looked = preview_branch(&without_pull_request(&shown, "cagents").unwrap(), "cagents");
    assert!(
        looked
            .human
            .contains("into main of acme/app, by a push to me/app\n"),
        "{}",
        looked.human
    );
    assert_eq!(
        no_branch(&to(None)),
        "fix/login has no remote on GitHub to be pushed to."
    );
}

#[test]
fn only_what_was_shown_is_acted_on() {
    let looked = CommandOutput {
        command: "work.land",
        data: json!({}),
        human: "how it is now".into(),
    };
    let check = |head: &str, into: &str| {
        as_shown((head, HEAD), Some((into, "main")), &looked).map_err(|error| error.message)
    };
    assert_eq!(check("4505df5630b8", "main"), Ok(()));
    assert_eq!(check(&HEAD.to_uppercase(), "main"), Ok(()));
    for given in ["", "4505df", "0000df5630b8", "HEAD~12", &format!("{HEAD}0")] {
        assert!(check(given, "main").is_err(), "{given}");
    }
    assert_eq!(
        check("4505df5630b8", "release").unwrap_err(),
        "It goes into main, not release.\n\nhow it is now"
    );
}

#[test]
fn what_is_over_or_unread_is_refused_before_anything_is_asked() {
    let pull = |state, head: Option<&str>| {
        let mut shown = login();
        let pull = shown.pull_request.as_mut().unwrap();
        pull.state = state;
        pull.head = head.map(str::to_owned);
        no_pull_request(&shown)
    };
    assert_eq!(
        pull(Some(PullRequestState::Merged), Some(HEAD)),
        "#7 is already merged."
    );
    assert_eq!(
        pull(Some(PullRequestState::Closed), Some(HEAD)),
        "#7 is already closed."
    );
    assert_eq!(pull(None, None), "GitHub shows no pull request #7.");
    assert!(pull(Some(PullRequestState::Open), None).contains("Restart cagents"));
}

/// One command never does the other's work: a pull request that somebody
/// opened since the branch was shown isn't merged by the command to open one.
#[test]
fn a_branch_and_a_pull_request_each_name_the_other_command() {
    assert_eq!(
        no_pull_request(&unopened()),
        "\
fix/login has no open pull request.
hint: `cagents work open-pr fix/login --project /work/app` shows what one would have"
    );
    assert_eq!(
        no_branch(&login()),
        "\
#7 is already open for it.
hint: `cagents work land https://github.com/acme/app/pull/7` shows how it stands, and how to merge it"
    );

    // One that is over is not what its branch has now.
    let mut again = Shown {
        pull_request: login().pull_request,
        ..unopened()
    };
    again.pull_request.as_mut().unwrap().state = Some(PullRequestState::Merged);
    assert!(without_pull_request(&again, "cagents").is_ok());
    assert!(no_pull_request(&again).contains("work open-pr"));

    // While GitHub can't be read, it may well have one.
    let unread = Shown {
        forge_error: Some("no network".into()),
        ..unopened()
    };
    let reason = "GitHub couldn't be read: no network";
    assert_eq!(no_pull_request(&unread), reason);
    assert_eq!(no_branch(&unread), reason);

    let landed = Shown {
        unopened: None,
        ..unopened()
    };
    assert_eq!(no_pull_request(&landed), "It has no pull request.");
    assert_eq!(
        no_branch(&landed),
        "fix/login has no commits that need a pull request."
    );
}

#[test]
fn only_what_was_done_succeeds() {
    let answer = |outcome| {
        answered(
            "work.land",
            outcome,
            "acme/app#7 wasn't merged",
            "cagents work show 7",
            |_| "Merged.".into(),
        )
    };
    let done = answer(Outcome::Merged).unwrap();
    assert_eq!(done.human, "Merged.");
    assert_eq!(done.data, json!({ "done": true, "outcome": "merged" }));

    let failed = |outcome| answer(outcome).err().unwrap();
    let refused = failed(Outcome::Refused {
        reason: "a check failed".into(),
    });
    assert_eq!(refused.kind, "work_refused");
    assert_eq!(refused.message, "acme/app#7 wasn't merged: a check failed");

    let lost = failed(Outcome::Unknown { reason: None });
    assert_eq!(lost.kind, "work_unknown");
    assert_eq!(
        lost.message,
        "\
GitHub's answer was lost, so it may have been done.
hint: `cagents work show 7` shows whether it was"
    );
}

/// The daemon may go on with what it was asked when its answer never comes.
#[test]
fn an_answer_that_never_comes_may_mean_that_it_was_done() {
    use cagents::terminal::ipc::ProtocolErrorCode;

    let said = |error| unanswered(error, "cagents work show 7");
    let lost = said(ControlError::ConnectionClosed);
    assert_eq!(lost.kind, "work_unknown");
    assert_eq!(
        lost.message,
        "\
the daemon closed the connection before responding. It may have been done.
hint: `cagents work show 7` shows whether it was"
    );
    for never_asked in [
        ControlError::NotSent(Box::new(ControlError::ConnectionClosed)),
        ControlError::Remote {
            code: ProtocolErrorCode::PermissionDenied,
            message: "Only the person can".into(),
            retryable: false,
        },
    ] {
        let refused = said(never_asked);
        assert_ne!(refused.kind, "work_unknown");
        assert!(
            !refused.message.contains("may have been"),
            "{}",
            refused.message
        );
    }
}

#[test]
fn a_commit_is_given_with_where_it_goes() {
    use cagents::control::grammar::Cli;
    use clap::Parser;

    let parses = |arguments: &[&str]| {
        let program = ["cagents", "work"].into_iter();
        Cli::try_parse_from(program.chain(arguments.iter().copied())).is_ok()
    };
    for verb in ["land", "open-pr"] {
        assert!(parses(&[verb, "fix/login"]));
        assert!(parses(&[
            verb,
            "fix/login",
            "--head",
            HEAD,
            "--into",
            "main"
        ]));
        assert!(!parses(&[verb, "fix/login", "--head", HEAD]));
        assert!(!parses(&[verb, "fix/login", "--into", "main"]));
    }
    assert!(parses(&["dismiss", "7", "--head", HEAD]));
}

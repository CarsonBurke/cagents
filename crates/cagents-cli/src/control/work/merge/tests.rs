use super::*;
use cagents::github::{
    fixture_pull_request,
    merging::{Against, Held, MergeMessage, Standing},
};
use clap::Parser;

const HEAD: &str = "abcdef0123456789abcdef0123456789abcdef01";

fn key() -> PullRequestKey {
    PullRequestKey::from_url("https://github.com/o/r/pull/7").unwrap()
}

fn question(method: MergeMethod, against: Vec<Against>, held: Option<Held>) -> Question {
    Question {
        pull_request: fixture_pull_request(7),
        read: None,
        message: (held.is_none() && method.makes_a_commit()).then(|| MergeMessage {
            title: "Count in digits (#7)".into(),
            body: "They line up.".into(),
        }),
        standing: Standing {
            head: HEAD.into(),
            base: "main".into(),
            methods: vec![method],
            against,
            held,
            without_checks: false,
            failed: Vec::new(),
        },
        left_out: Vec::new(),
    }
}

fn arguments(extra: &[&str]) -> MergeArgs {
    let cli = super::super::super::Cli::try_parse_from(
        ["cagents", "work", "merge", "7"]
            .into_iter()
            .chain(extra.iter().copied()),
    )
    .unwrap();
    let super::super::super::TopCommand::Work {
        command: Some(WorkCommand::Merge(arguments)),
        ..
    } = cli.command
    else {
        panic!("a merge");
    };
    arguments
}

#[test]
fn it_merges_exactly_what_the_plan_showed() {
    let question = question(MergeMethod::Squash, Vec::new(), None);
    let merge = confirmed(key(), &question, &arguments(&["--head", "ABCDEF0"])).unwrap();
    assert_eq!(merge.pull_request, key());
    assert_eq!(merge.head, HEAD);
    assert_eq!(merge.base, "main");
    assert_eq!(merge.method, MergeMethod::Squash);
    assert_eq!(merge.message, question.message);
    assert!(merge.despite.is_empty());
}

#[test]
fn another_commit_or_what_holds_it_back_stops_it_even_with_anyway() {
    let open = question(MergeMethod::Squash, Vec::new(), None);
    for head in ["1234567", "abcdef", ""] {
        let arguments = arguments(&["--anyway", "--head", head]);
        let refused = confirmed(key(), &open, &arguments).unwrap_err();
        // A dry run, which only shows the plan, asks the same of it.
        assert_eq!(still_at(HEAD, &arguments).unwrap_err(), refused);
    }
    still_at(HEAD, &arguments(&["--dry-run", "--head", "abcdef0"])).unwrap();
    still_at(HEAD, &arguments(&["--dry-run"])).unwrap();
    for held in [Held::Conflicts, Held::Draft, Held::Blocked, Held::Behind] {
        let held = question(MergeMethod::Squash, Vec::new(), Some(held));
        confirmed(key(), &held, &arguments(&["--anyway"])).unwrap_err();
    }
}

#[test]
fn what_is_against_it_takes_anyway_and_is_sent_along() {
    let against = vec![Against::FailedCheck("build".into())];
    let question = question(MergeMethod::Squash, against.clone(), None);
    confirmed(key(), &question, &arguments(&["--yes"])).unwrap_err();
    let merge = confirmed(key(), &question, &arguments(&["--yes", "--anyway"])).unwrap();
    assert_eq!(merge.despite, against);
    let human = question_human(&question);
    assert!(human.contains("1 check didn't pass: build"), "{human}");
}

#[test]
fn a_rebase_takes_no_message() {
    let question = question(MergeMethod::Rebase, Vec::new(), None);
    let merge = confirmed(key(), &question, &arguments(&[])).unwrap();
    assert_eq!(merge.message, None);
    confirmed(key(), &question, &arguments(&["--title", "Mine"])).unwrap_err();
}

#[test]
fn the_plan_says_what_would_be_done_and_what_holds_it_back() {
    let open = question(MergeMethod::Squash, Vec::new(), None);
    assert_eq!(
        question_human(&open),
        "#7 Change 7: https://github.com/o/r/pull/7\n\
         Squash and merge abcdef012345 into main\n\
         Its commit says:\n  Count in digits (#7)\n\n  They line up."
    );
    let held = question(MergeMethod::Squash, Vec::new(), Some(Held::Conflicts));
    let human = question_human(&held);
    assert!(
        human.ends_with(
            "Can't be merged now. It conflicts with main. Resolve that on its branch first."
        ),
        "{human}"
    );
    assert_eq!(
        question_json(&held)["held"],
        "It conflicts with main. Resolve that on its branch first."
    );
}

/// Only a refusal the daemon gave before it sent anything says that nothing
/// was merged.
#[test]
fn a_lost_answer_may_have_merged() {
    let remote = |code, retryable| ControlError::Remote {
        code,
        message: "no".into(),
        retryable,
    };
    assert!(may_have_arrived(&ControlError::ConnectionClosed));
    assert!(may_have_arrived(&remote(
        ProtocolErrorCode::Internal,
        false
    )));
    assert!(!may_have_arrived(&remote(
        ProtocolErrorCode::PermissionDenied,
        false
    )));
    assert!(!may_have_arrived(&remote(
        ProtocolErrorCode::Internal,
        true
    )));
}

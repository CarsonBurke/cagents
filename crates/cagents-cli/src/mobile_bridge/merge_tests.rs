use cagents::{
    github::{
        fixture_pull_request,
        merging::{Reply, Standing},
    },
    work::{self as board_work, Item, PullRequestState},
};

use super::*;
use crate::mobile_bridge::board::{item_id, tests::Computer};

const URL: &str = "https://github.com/acme/shop/pull/7";

fn key(url: &str) -> PullRequestKey {
    PullRequestKey::from_url(url).unwrap()
}

/// A listed branch with pull request #7.
fn listed(computer: &Computer) -> Item {
    Item {
        pull_request: Some(board_work::PullRequest {
            number: 7,
            title: "Count in digits".into(),
            url: URL.into(),
            state: PullRequestState::Open,
            draft: false,
            head_oid: "a".repeat(40),
            contains_local_head: true,
            checks: None,
            review: None,
            updated_at: "2026-10-21T00:00:30Z".into(),
            read: None,
            size: None,
            created_at: None,
            mergeable: Some(true),
        }),
        ..computer.item()
    }
}

fn question(against: Vec<Against>, held: Option<Held>) -> Question {
    Question {
        pull_request: fixture_pull_request(7),
        read: None,
        message: held.is_none().then(|| MergeMessage {
            title: "Count in digits (#7)".into(),
            body: "They line up.".into(),
        }),
        standing: Standing {
            head: "a".repeat(40),
            base: "main".into(),
            methods: vec![MergeMethod::Squash, MergeMethod::Merge],
            against,
            held,
            without_checks: false,
            failed: Vec::new(),
        },
        left_out: vec!["Assisted-by: GPT-5".into()],
    }
}

/// What the daemon is asked for `call`, and what the phone hears once it
/// answers `reply`.
fn answer(
    call: impl FnOnce(String) -> api::Call,
    reply: Result<Option<Reply>, ControlError>,
) -> (Option<merging::Request>, Result<api::Reply, api::Error>) {
    let computer = Computer::new();
    let item = listed(&computer);
    let call = call(item_id(&item));
    let mut asked = None;
    let answer = Request::of(call)
        .unwrap()
        .answer(&computer.board(vec![item]), |request| {
            asked = Some(request);
            reply
        });
    (asked, answer)
}

fn offered(question: Question) -> api::MergeOffer {
    let ask = |item| api::Call::AskMerge {
        item,
        shown: Some("b".repeat(40)),
    };
    let (asked, answer) = answer(ask, Ok(Some(Reply::Question(Box::new(question)))));
    assert_eq!(
        asked,
        Some(merging::Request::Ask(Asked {
            pull_request: key(URL),
            shown: Some("b".repeat(40)),
        }))
    );
    *answer.unwrap().merge.unwrap()
}

fn words(title: &str, body: &str) -> Option<api::MergeWords> {
    Some(api::MergeWords {
        title: title.into(),
        body: body.into(),
    })
}

fn merge(
    seen: &str,
    message: Option<api::MergeWords>,
    anyway: bool,
    reply: Result<Option<Reply>, ControlError>,
) -> (Option<merging::Request>, Result<api::Reply, api::Error>) {
    let call = |item| api::Call::MergePullRequest {
        item,
        seen: seen.into(),
        message,
        anyway,
    };
    answer(call, reply)
}

fn merged() -> Result<Option<Reply>, ControlError> {
    Ok(Some(Reply::Merged {
        pull_request: Box::new(fixture_pull_request(7)),
        read: None,
    }))
}

#[test]
fn what_was_shown_is_what_is_merged() {
    let offer = offered(question(Vec::new(), None));
    assert_eq!(
        (offer.verb.as_str(), offer.base.as_str()),
        ("Squash and merge", "main")
    );
    assert_eq!(
        (offer.repository.as_str(), offer.head.as_str()),
        ("acme/shop", "feature")
    );
    assert_eq!(offer.commit, "a".repeat(40));
    assert_eq!(
        offer.message,
        words("Count in digits (#7)", "They line up.")
    );
    assert_eq!(offer.left_out, ["Assisted-by: GPT-5"]);
    assert!(offer.against.is_empty() && offer.held.is_none());

    let seen = offer.seen.unwrap();
    let (asked, done) = merge(&seen, words(" Say it ", "Why.\n"), false, merged());
    assert_eq!(done.unwrap().done.unwrap().text, "Merged #7 into main.");
    assert_eq!(
        asked,
        Some(merging::Request::Merge(Box::new(Confirmed {
            pull_request: key(URL),
            head: "a".repeat(40),
            base: "main".into(),
            method: MergeMethod::Squash,
            message: Some(MergeMessage {
                title: "Say it".into(),
                body: "Why.".into(),
            }),
            despite: Vec::new(),
        })))
    );
}

#[test]
fn what_stands_against_it_is_said_and_takes_the_persons_word() {
    let against = vec![
        Against::NewCommits("a".repeat(40)),
        Against::FailedCheck("test".into()),
        Against::RunningCheck("lint".into()),
    ];
    let offer = offered(question(against.clone(), None));
    assert_eq!(offer.against, merging::said(&against));
    let seen = offer.seen.unwrap();
    let (asked, refused) = merge(&seen, words("Say it", ""), false, merged());
    assert_eq!(asked, None);
    assert_eq!(refused.unwrap_err().code, api::ErrorCode::BadRequest);
    // The daemon is told all the person was, to tell what is new since.
    let (asked, done) = merge(&seen, words("Say it", ""), true, merged());
    assert!(done.is_ok());
    let Some(merging::Request::Merge(confirmed)) = asked else {
        panic!("not asked to merge: {asked:?}");
    };
    assert_eq!(confirmed.despite, against);
}

#[test]
fn one_that_is_held_back_offers_no_merge() {
    let offer = offered(question(Vec::new(), Some(Held::Conflicts)));
    assert_eq!(offer.seen, None);
    assert_eq!(
        offer.held.as_deref(),
        Some("It conflicts with main. Resolve that on its branch first.")
    );
    assert!(!offer.again && !offer.merged);
    assert!(offered(question(Vec::new(), Some(Held::Settling))).again);
    assert!(offered(question(Vec::new(), Some(Held::Merged))).merged);
}

#[test]
fn only_the_items_own_pull_request_and_a_whole_confirmation_reach_the_daemon() {
    let seen = offered(question(Vec::new(), None)).seen.unwrap();
    let another = seen.replace("shop", "till");
    assert_ne!(seen, another);
    let rebases = seen.replace("squash", "rebase");
    assert_ne!(seen, rebases);
    for (seen, message) in [
        (another.as_str(), words("Say it", "")),
        ("", words("Say it", "")),
        ("9d2a", words("Say it", "")),
        (&seen, None),
        (&seen, words(" ", "Why.")),
        (&rebases, words("Say it", "")),
    ] {
        let (asked, refused) = merge(seen, message, true, merged());
        assert_eq!(asked, None, "{seen}");
        assert_eq!(refused.unwrap_err().code, api::ErrorCode::BadRequest);
    }
    let (asked, done) = merge(&rebases, None, false, merged());
    assert!(asked.is_some() && done.is_ok());
}

#[test]
fn a_merge_that_may_have_happened_is_never_called_refused() {
    let seen = offered(question(Vec::new(), None)).seen.unwrap();
    let code = |reply| {
        merge(&seen, words("Say it", ""), false, reply)
            .1
            .unwrap_err()
            .code
    };
    for reply in [
        Ok(Some(Reply::Unknown("It may have merged.".into()))),
        Ok(Some(Reply::Question(Box::new(question(Vec::new(), None))))),
        Err(ControlError::ConnectionClosed),
    ] {
        assert_eq!(code(reply), api::ErrorCode::OutcomeUnknown);
    }
    for reply in [
        Ok(Some(Reply::Failed("A check failed since.".into()))),
        Ok(None),
        Err(ControlError::NotSent(Box::new(
            ControlError::ConnectionClosed,
        ))),
    ] {
        assert_eq!(code(reply), api::ErrorCode::Unavailable);
    }
}

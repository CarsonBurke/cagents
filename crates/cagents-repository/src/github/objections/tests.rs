use std::collections::VecDeque;

use serde_json::{Value, json};

use super::*;

/// The commit whose ID is all `digit`.
fn commit(digit: char) -> String {
    digit.to_string().repeat(40)
}

/// A comment made at the commit `head`.
fn comment(id: &str, head: char, body: &str) -> Value {
    json!({
        "id": id, "body": body, "commit": {"oid": commit(head)},
        "authorCanPushToRepository": true, "viewerDidAuthor": false,
    })
}

fn record(id: &str, head: char, verdict: &str, by: &str) -> Value {
    let body = format!(
        "**Review of `{}`: {verdict}**\n\nBy {by}.\n\nTried:\n\n- it",
        commit(head)
    );
    comment(id, head, &body)
}

fn verdict(id: &str, state: &str, by: &str) -> Value {
    json!({"id": id, "state": state, "author": {"login": by}, "commit": {"oid": commit('a')}})
}

fn comments(nodes: &[Value], before: Option<&str>) -> Value {
    json!({"nodes": nodes, "pageInfo":
        {"hasPreviousPage": before.is_some(), "startCursor": before}})
}

/// A pull request whose commits are `a`, `b` and `c`.
fn reviewed(verdicts: &[Value], recorded: Value) -> Value {
    let history: Vec<_> = ['a', 'b', 'c']
        .map(|digit| json!({"commit": {"oid": commit(digit)}}))
        .into();
    json!({
        "latestOpinionatedReviews": {"nodes": verdicts,
            "pageInfo": {"hasNextPage": false, "endCursor": null}},
        "recorded": recorded,
        "history": {"nodes": history},
    })
}

/// GitHub with these older pages of comments.
struct Older(Mutex<VecDeque<Value>>);

impl ProcessExecutor for Older {
    fn execute(
        &self,
        command: &CommandSpec,
        _: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        assert!(command.arguments.iter().any(|it| it == "before=older"));
        let page = self.0.lock().unwrap().pop_front().expect("one more page");
        let body = json!({"data": {"repository": {"pullRequest": {"recorded": page}}}});
        Ok(ProcessOutput {
            success: true,
            exit_code: Some(0),
            signal: None,
            stdout: body.to_string().into_bytes(),
            stderr: Vec::new(),
        })
    }
}

fn read(pull_request: &Value, older: Vec<Value>) -> Result<Vec<Objection>, GitHubError> {
    let repository = GitHubRepoKey::new("objections.invalid", None, "o", "r").unwrap();
    GitHubService::new("gh", Arc::new(Older(Mutex::new(older.into())))).standing_objections(
        &PullRequestKey::new(repository, 7).unwrap(),
        pull_request,
        &CancellationToken::new(),
    )
}

/// The IDs of the comments, oldest first, that still stand.
fn stand(recorded: &[Value]) -> Vec<String> {
    read(&reviewed(&[], comments(recorded, None)), Vec::new())
        .unwrap()
        .into_iter()
        .map(|objection| objection.review)
        .collect()
}

#[test]
fn both_forms_say_who_asks_and_how_long_ago() {
    let pull_request = reviewed(
        &[
            verdict("R1", "CHANGES_REQUESTED", "ann"),
            verdict("R2", "APPROVED", "bo"),
        ],
        comments(
            &[
                record("R3", 'c', "changes needed", "Cy, who runs the tests"),
                record("R4", 'e', "changes needed", "Di"),
                record("R5", 'c', "approved", "Ed"),
            ],
            None,
        ),
    );
    let objections = read(&pull_request, Vec::new()).unwrap();
    let said: Vec<_> = objections
        .iter()
        .map(|it| (it.review.as_str(), it.by.as_str(), it.commits_since))
        .collect();
    assert_eq!(
        said,
        [
            ("R1", "ann", Some(2)),
            ("R3", "Cy, who runs the tests", Some(0)),
            ("R4", "Di", None),
        ]
    );
    assert_eq!(
        asked_for_changes(&objections),
        "ann asked for changes at aaaaaaaaaaaa (2 commits since); \
         Cy, who runs the tests asked for changes at cccccccccccc; \
         Di asked for changes at eeeeeeeeeeee (before the branch was rewritten)"
    );
}

#[test]
fn a_later_review_settles_one_that_asked_for_changes() {
    let asks = || record("no", 'a', "changes needed", "Ann");
    let saying = |text: String| comment("yes", 'b', &text);
    let (a, b) = (commit('a'), commit('b'));
    assert_eq!(stand(&[asks()]), ["no"]);
    for later in [
        record("yes", 'c', "approved", "ann"),
        saying(format!(
            "**Review of the change from `{a}` to `{b}`: approved**\n\nBy Bo.\n\n"
        )),
        comment(
            "yes",
            'a',
            &format!("**Review of `{a}`: approved**\n\nBy Bo.\n\nOverrules Ann.\n\n"),
        ),
    ] {
        assert!(stand(&[asks(), later.clone()]).is_empty(), "{later}");
        assert_eq!(stand(&[later, asks()]), ["no"], "it only looks back");
    }
    // Asking again leaves one, and nobody else settles it by approving.
    let again = record("again", 'b', "changes needed", "Ann");
    assert_eq!(stand(&[asks(), again]), ["again"]);
    for later in [
        record("yes", 'c', "approved", "Bo"),
        saying(format!(
            "**Review of `{b}`: approved**\n\nBy Bo.\n\nOverrules Ann.\n\n"
        )),
    ] {
        assert_eq!(stand(&[asks(), later]), ["no"]);
    }
}

#[test]
fn what_anyone_could_write_is_not_heeded() {
    let mut from_outside = record("outside", 'a', "changes needed", "Ann");
    from_outside["authorCanPushToRepository"] = json!(false);
    let mut elsewhere = record("elsewhere", 'a', "changes needed", "Ann");
    elsewhere["commit"]["oid"] = json!(commit('b'));
    let quoted = format!(
        "> **Review of `{}`: changes needed**\n\nBy Ann.\n\n",
        commit('a')
    );
    let ignored = [
        from_outside.clone(),
        elsewhere,
        comment("quoted", 'a', &quoted),
        comment("prose", 'a', "Changes needed, I think."),
    ];
    assert!(stand(&ignored).is_empty());
    from_outside["viewerDidAuthor"] = json!(true);
    assert_eq!(stand(&[from_outside]), ["outside"]);
}

#[test]
fn every_review_is_read_or_it_fails() {
    let settled = record("yes", 'c', "approved", "Ann");
    let newest = reviewed(&[], comments(&[settled], Some("older")));
    let older = || {
        vec![
            comments(&[record("bo", 'b', "changes needed", "Bo")], Some("older")),
            comments(&[record("ann", 'a', "changes needed", "Ann")], None),
        ]
    };
    let objections = read(&newest, older()).unwrap();
    assert_eq!(objections.len(), 1);
    assert_eq!(objections[0].review, "bo");

    let mut lost = newest.clone();
    lost["recorded"]["pageInfo"]["startCursor"] = Value::Null;
    assert!(read(&lost, Vec::new()).is_err());
    let mut crowded = reviewed(&[], comments(&[], None));
    crowded["latestOpinionatedReviews"]["pageInfo"]["hasNextPage"] = json!(true);
    assert!(read(&crowded, Vec::new()).is_err());
    assert!(read(&json!({}), Vec::new()).is_err());
}

#[test]
fn they_are_read_without_the_rest_of_the_pull_request() {
    struct Reviewed(Value);
    impl ProcessExecutor for Reviewed {
        fn execute(
            &self,
            command: &CommandSpec,
            _: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let asked = command.arguments.iter().any(|argument| {
                let argument = argument.to_string_lossy();
                argument.contains("{...Reviewed}") && argument.ends_with(FRAGMENT)
            });
            assert!(asked);
            let body = json!({"data": {"repository": {"pullRequest": self.0}}});
            Ok(ProcessOutput {
                success: true,
                exit_code: Some(0),
                signal: None,
                stdout: body.to_string().into_bytes(),
                stderr: Vec::new(),
            })
        }
    }
    let repository = GitHubRepoKey::new("only-objections.invalid", None, "o", "r").unwrap();
    let key = PullRequestKey::new(repository, 7).unwrap();
    let read = |pull_request| {
        GitHubService::new("gh", Arc::new(Reviewed(pull_request)))
            .objections(&key, &CancellationToken::new())
    };
    let refused = reviewed(
        &[verdict("R1", "CHANGES_REQUESTED", "ann")],
        comments(&[], None),
    );
    assert_eq!(read(refused).unwrap()[0].review, "R1");
    assert!(
        read(Value::Null).is_err(),
        "a pull request that isn't there"
    );
}

/// Whoever is told of a review is pointed at that one, by a number that
/// nothing else in its address can change.
#[test]
fn a_review_is_known_by_the_number_its_address_ends_in() {
    let at = |url: Value| {
        let mut verdict = verdict("R1", "CHANGES_REQUESTED", "ann");
        verdict["url"] = url;
        let read = read(&reviewed(&[verdict], comments(&[], None)), Vec::new());
        read.unwrap()[0].number
    };
    let page = "https://github.example/o/r/pull/7";
    assert_eq!(
        at(json!(format!("{page}#pullrequestreview-3521867004"))),
        Some(3_521_867_004)
    );
    for other in [
        json!(null),
        json!(page),
        json!(format!("{page}#pullrequestreview-")),
        json!(format!("{page}#pullrequestreview-+7")),
        json!(format!("{page}#pullrequestreview-7 and more")),
        json!(format!("{page}#pullrequestreview-99999999999999999999999")),
    ] {
        assert_eq!(at(other.clone()), None, "{other}");
    }

    let mut comment = record("R3", 'c', "changes needed", "Cy");
    comment["url"] = json!(format!("{page}#pullrequestreview-12"));
    let read = read(&reviewed(&[], comments(&[comment], None)), Vec::new());
    assert_eq!(read.unwrap()[0].number, Some(12));
}

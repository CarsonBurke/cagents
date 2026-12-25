use serde_json::{Value, json};

use super::*;

const HEAD: char = 'a';

fn commit(digit: char) -> String {
    digit.to_string().repeat(40)
}

fn key() -> PullRequestKey {
    PullRequestKey::new(
        GitHubRepoKey::new("merging.invalid", None, "o", "r").unwrap(),
        1,
    )
    .unwrap()
}

fn run(name: &str, status: &str, conclusion: Option<&str>, started: u8) -> Value {
    json!({
        "__typename": "CheckRun", "name": name, "status": status, "conclusion": conclusion,
        "detailsUrl": null, "startedAt": format!("2026-11-01T00:{started:02}:00Z"),
        "completedAt": null, "checkSuite": {"workflowRun": {"workflow": {"name": "CI"}}},
    })
}

/// A run GitHub has yet to find a runner for.
fn queued(name: &str) -> Value {
    let mut run = run(name, "QUEUED", None, 0);
    run["startedAt"] = Value::Null;
    run
}

/// What GitHub says of a pull request that is ready, with these `checks` and
/// their verdict.
fn repository(status: &str, verdict: Option<&str>, checks: &[Value]) -> Value {
    let rollup = verdict.map(|verdict| {
        json!({"state": verdict, "contexts": {"totalCount": checks.len(),
            "pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": checks}})
    });
    json!({
        "viewerPermission": "WRITE",
        "viewerDefaultMergeMethod": "REBASE",
        "mergeCommitAllowed": false,
        "squashMergeAllowed": true,
        "rebaseMergeAllowed": true,
        "pullRequest": {
            "id": "PR_1", "number": 1, "title": "Change", "state": "OPEN", "isDraft": false,
            "headRefName": "feature", "headRefOid": commit(HEAD),
            "baseRefName": "main", "baseRefOid": commit('b'),
            "updatedAt": "2026-11-01T00:00:00Z", "url": "https://merging.invalid/o/r/pull/1",
            "viewerDidAuthor": false,
            "mergeStateStatus": status,
            "commits": {"nodes": [{"commit": {"statusCheckRollup": rollup}}]},
            "latestOpinionatedReviews": {"nodes": [],
                "pageInfo": {"hasNextPage": false, "endCursor": null}},
            "recorded": {"nodes": [], "pageInfo": {"hasPreviousPage": false, "startCursor": null}},
            "history": {"nodes": [{"commit": {"oid": commit(HEAD)}}]},
            "reviews": {"nodes": [], "pageInfo": {"hasNextPage": false, "endCursor": null}},
            "files": {"nodes": [], "pageInfo": {"hasNextPage": false, "endCursor": null}},
        },
    })
}

/// A day after `repository`'s pull request last changed.
const NOW: u64 = CHANGED + 24 * 60 * 60 * 1000;
/// 2026-11-01T00:00:00Z.
const CHANGED: u64 = 1_793_491_200_000;

fn standing(repository: &Value) -> Standing {
    standing_at(repository, NOW)
}

fn standing_at(repository: &Value, now_unix_ms: u64) -> Standing {
    Standing::read(repository, &key().repository, Some(&[]), now_unix_ms).unwrap()
}

fn objection(review: &str) -> Objection {
    Objection {
        review: review.into(),
        number: None,
        by: "Ann".into(),
        head: Some(commit(HEAD)),
        commits_since: Some(2),
    }
}

#[test]
fn a_ready_pull_request_has_nothing_against_it() {
    let read = standing(&repository("CLEAN", None, &[]));
    assert_eq!(read.head, commit(HEAD));
    assert_eq!(read.base, "main");
    assert_eq!(read.methods, [MergeMethod::Rebase, MergeMethod::Squash]);
    assert!(read.against.is_empty() && read.held.is_none(), "{read:?}");
}

#[test]
fn a_failed_check_keeps_its_workflow_and_link() {
    let mut linked = run("test", "COMPLETED", Some("FAILURE"), 1);
    linked["detailsUrl"] = "https://merging.invalid/o/r/actions/runs/1/job/2".into();
    let checks = [
        linked,
        run("lint", "COMPLETED", Some("CANCELLED"), 1),
        run("docs", "IN_PROGRESS", None, 1),
    ];
    let read = standing(&repository("UNSTABLE", Some("FAILURE"), &checks));
    let failed: Vec<_> = read
        .failed
        .iter()
        .map(|check| {
            (
                check.workflow.as_str(),
                check.name.as_str(),
                check.state.0.as_str(),
                check.link.as_str(),
            )
        })
        .collect();
    assert_eq!(
        failed,
        [
            // One without a page of its own is on the pull request's.
            (
                "CI",
                "lint",
                "CANCELLED",
                "https://merging.invalid/o/r/pull/1"
            ),
            (
                "CI",
                "test",
                "FAILURE",
                "https://merging.invalid/o/r/actions/runs/1/job/2"
            ),
        ]
    );

    // Another program reads what it always has.
    let sent = serde_json::to_value(&read).unwrap();
    assert!(sent.get("failed").is_none());
    let received: Standing = serde_json::from_value(sent).unwrap();
    assert!(received.failed.is_empty() && received.against == read.against);
}

#[test]
fn what_github_will_not_merge_is_held_and_says_why() {
    for (status, held) in [
        ("DIRTY", Held::Conflicts),
        ("BEHIND", Held::Behind),
        ("BLOCKED", Held::Blocked),
        ("DRAFT", Held::Draft),
        ("UNKNOWN", Held::Settling),
        ("SOMETHING_NEW", Held::Settling),
    ] {
        let read = standing(&repository(status, None, &[]));
        assert_eq!(read.held, Some(held), "{status}");
    }
    for status in ["CLEAN", "HAS_HOOKS", "UNSTABLE"] {
        assert_eq!(standing(&repository(status, None, &[])).held, None);
    }
    for (state, held) in [("MERGED", Held::Merged), ("CLOSED", Held::Closed)] {
        let mut repository = repository("UNKNOWN", None, &[]);
        repository["pullRequest"]["state"] = state.into();
        assert_eq!(standing(&repository).held, Some(held));
    }
    let repository_name = || "o/r".to_owned();
    for permission in [json!("READ"), json!("TRIAGE"), json!(null)] {
        let mut repository = repository("CLEAN", None, &[]);
        repository["viewerPermission"] = permission;
        let held = Held::NotPermitted {
            repository: repository_name(),
        };
        assert_eq!(standing(&repository).held, Some(held));
    }
    let mut none = repository("CLEAN", None, &[]);
    none["squashMergeAllowed"] = false.into();
    none["rebaseMergeAllowed"] = false.into();
    let held = Held::NoMethod {
        repository: repository_name(),
    };
    assert_eq!(standing(&none).held, Some(held));
}

#[test]
fn reviews_that_were_not_all_read_hold_it_and_ones_that_object_stand_against_it() {
    let repository = repository("CLEAN", None, &[]);
    let key = key().repository;
    let unread = Standing::read(&repository, &key, None, NOW).unwrap();
    assert_eq!(unread.held, Some(Held::ReviewsUnread));
    let read = Standing::read(&repository, &key, Some(&[objection("R1")]), NOW).unwrap();
    assert_eq!(read.held, None);
    assert_eq!(
        said(&read.against),
        ["Ann asked for changes at aaaaaaaaaaaa (2 commits since)"]
    );
}

#[test]
fn checks_stand_against_it_by_their_last_run() {
    let read = standing(&repository(
        "UNSTABLE",
        Some("FAILURE"),
        &[
            run("build", "COMPLETED", Some("FAILURE"), 1),
            run("build", "COMPLETED", Some("SUCCESS"), 2),
            run("lint", "COMPLETED", Some("SUCCESS"), 1),
            run("lint", "COMPLETED", Some("FAILURE"), 2),
            run("docs", "COMPLETED", Some("CANCELLED"), 1),
            run("test", "IN_PROGRESS", None, 1),
            run("skip", "COMPLETED", Some("SKIPPED"), 1),
            // Run again, and not started yet.
            queued("deploy"),
            run("deploy", "COMPLETED", Some("CANCELLED"), 1),
            // A run still going hides no failure.
            run("e2e", "IN_PROGRESS", None, 1),
            run("e2e", "COMPLETED", Some("FAILURE"), 2),
        ],
    ));
    assert_eq!(read.held, None);
    assert_eq!(
        said(&read.against),
        [
            "3 checks didn't pass: docs, e2e, lint",
            "2 checks are still running: deploy, test"
        ]
    );
    // GitHub's own verdict passes the earlier failure over.
    let passed = [run("build", "COMPLETED", Some("FAILURE"), 1)];
    let read = standing(&repository("CLEAN", Some("SUCCESS"), &passed));
    assert!(read.against.is_empty());
    // One it doesn't name still counts.
    for (status, verdict) in [("UNSTABLE", None), ("CLEAN", Some("FAILURE"))] {
        let read = standing(&repository(status, verdict, &[]));
        assert_eq!(read.against, [Against::Checks], "{status}");
    }
}

/// GitHub's verdict stays a failure over a cancelled check that was run
/// again. The row shows that as passed, and the question has nothing to add.
#[test]
fn a_cancelled_check_that_passed_when_run_again_does_not_stand_against_it() {
    let again = [
        run("test", "COMPLETED", Some("CANCELLED"), 1),
        run("test", "COMPLETED", Some("SUCCESS"), 2),
    ];
    for status in ["CLEAN", "HAS_HOOKS", "UNSTABLE"] {
        let read = standing(&repository(status, Some("FAILURE"), &again));
        assert!(read.against.is_empty(), "{status}: {:?}", read.against);
        assert_eq!(read.held, None, "{status}");
    }

    // A required check may be missing, or the verdict be over something else.
    for (status, verdict) in [
        ("BLOCKED", "FAILURE"),
        ("UNKNOWN", "FAILURE"),
        ("UNSTABLE", "ERROR"),
        ("UNSTABLE", "PENDING"),
        ("UNSTABLE", "EXPECTED"),
        ("UNSTABLE", "SOMETHING_NEW"),
        ("UNSTABLE", "SUCCESS"),
    ] {
        let read = standing(&repository(status, Some(verdict), &again));
        assert_eq!(read.against, [Against::Checks], "{status} {verdict}");
    }
    // Another check beside it still speaks for itself.
    let with = |other: Value| {
        let checks = [again[0].clone(), again[1].clone(), other];
        standing(&repository("UNSTABLE", Some("FAILURE"), &checks)).against
    };
    assert_eq!(
        with(run("lint", "COMPLETED", Some("CANCELLED"), 1)),
        [Against::FailedCheck("lint".into())]
    );
    assert_eq!(with(queued("lint")), [Against::RunningCheck("lint".into())]);
    let unknown = run("lint", "COMPLETED", Some("SOMETHING_NEW"), 1);
    assert_eq!(with(unknown), [Against::Checks]);
    // One that wasn't listed may have failed.
    let mut more = repository("UNSTABLE", Some("FAILURE"), &again);
    more["pullRequest"]["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"]["totalCount"] =
        json!(3);
    assert_eq!(standing(&more).against, [Against::UnlistedChecks(1)]);
}

/// A finished run of the check `name` for `event`.
fn run_for(event: &str, name: &str, conclusion: &str, started: u8) -> Value {
    let mut run = run(name, "COMPLETED", Some(conclusion), started);
    run["checkSuite"]["workflowRun"]["event"] = event.into();
    run
}

#[test]
fn a_run_for_one_event_does_not_hide_how_another_ended() {
    let against = |checks: &[Value]| {
        said(&standing(&repository("UNSTABLE", Some("FAILURE"), checks)).against)
    };
    for (first, second) in [(1, 2), (2, 1)] {
        let two = |name: &str, one: &str, other: &str| {
            [
                run_for("pull_request", name, one, first),
                run_for("push", name, other, second),
            ]
        };
        assert_eq!(
            against(&two("test", "FAILURE", "SUCCESS")),
            ["1 check didn't pass: test"]
        );
        assert_eq!(
            against(&two("test", "FAILURE", "FAILURE")),
            ["1 check didn't pass: test"]
        );
        // One a workflow skips for an event is judged by its other run.
        let mut checks = two("lint", "SKIPPED", "SUCCESS").to_vec();
        checks.extend(two("test", "FAILURE", "SUCCESS"));
        assert_eq!(against(&checks), ["1 check didn't pass: test"]);
    }
    // Run again for the event it failed for, it passed.
    let again = [
        run_for("pull_request", "lint", "FAILURE", 1),
        run_for("push", "lint", "SUCCESS", 2),
        run_for("pull_request", "lint", "SUCCESS", 3),
        run_for("push", "test", "FAILURE", 1),
    ];
    assert_eq!(against(&again), ["1 check didn't pass: test"]);
}

#[test]
fn a_failed_check_is_kept_for_each_event_it_failed_for() {
    let linked = |event: &str, conclusion: &str, started: u8| {
        let mut run = run_for(event, "test", conclusion, started);
        run["detailsUrl"] = format!("https://merging.invalid/{event}/{started}").into();
        run
    };
    let failed = |checks: &[Value]| -> Vec<(String, String)> {
        standing(&repository("UNSTABLE", Some("FAILURE"), checks))
            .failed
            .into_iter()
            .map(|check| (check.event, check.link.into()))
            .collect()
    };
    let kept = |event: &str, started: u8| {
        (
            event.to_owned(),
            format!("https://merging.invalid/{event}/{started}"),
        )
    };
    // The last run for an event stands for those before it, and for no other
    // event's.
    let mut checks = vec![
        linked("pull_request", "FAILURE", 1),
        linked("pull_request", "FAILURE", 2),
        linked("push", "SUCCESS", 3),
    ];
    assert_eq!(failed(&checks), [kept("pull_request", 2)]);
    checks.push(linked("push", "FAILURE", 4));
    assert_eq!(failed(&checks), [kept("pull_request", 2), kept("push", 4)]);
    checks.push(linked("pull_request", "SUCCESS", 5));
    assert_eq!(failed(&checks), [kept("push", 4)]);
}

/// GitHub lists a required status that has yet to report as expected, or only
/// lets its verdict tell of it.
#[test]
fn a_required_check_that_is_missing_stands_against_it_beside_runs_for_two_events() {
    let against = |checks: &[Value]| {
        said(&standing(&repository("BLOCKED", Some("EXPECTED"), checks)).against)
    };
    let mut checks = vec![
        run_for("pull_request", "test", "SKIPPED", 1),
        run_for("push", "test", "SUCCESS", 2),
    ];
    assert_eq!(against(&checks), ["Not every check has passed"]);
    checks.push(json!({
        "__typename": "StatusContext", "context": "deploy", "state": "EXPECTED",
        "targetUrl": null, "createdAt": "2026-11-01T00:00:00Z",
    }));
    assert_eq!(against(&checks), ["1 check is still running: deploy"]);
}

/// Right after a push GitHub lists no checks for a repository that has some,
/// and the question says so for as long as the list of work does.
#[test]
fn checks_that_may_still_start_stand_against_it_and_none_at_all_do_not() {
    let minute = 60 * 1000;
    let unchecked = repository("CLEAN", None, &[]);
    let pushed = standing_at(&unchecked, CHANGED + minute);
    assert_eq!(pushed.against, [Against::ChecksMayStart]);
    assert_eq!(pushed.held, None, "it can be merged anyway");
    assert!(!pushed.without_checks);
    assert_eq!(
        said(&pushed.against),
        ["It changed a few minutes ago, so checks may still start"]
    );
    let later = standing_at(&unchecked, CHANGED + 11 * minute);
    assert!(later.against.is_empty());
    assert!(later.without_checks);

    // Ones that ran speak for themselves, however lately it changed.
    let passed = [run("test", "COMPLETED", Some("SUCCESS"), 1)];
    let checked = repository("CLEAN", Some("SUCCESS"), &passed);
    let checked = standing_at(&checked, CHANGED + minute);
    assert!(checked.against.is_empty() && !checked.without_checks);
    // One that changed nobody knows when may get some.
    let mut undated = unchecked;
    undated["pullRequest"]["updatedAt"] = json!(null);
    assert_eq!(standing(&undated).against, [Against::ChecksMayStart]);
}

/// Checks GitHub's answer leaves out aren't taken for having none.
#[test]
fn checks_that_were_not_read_hold_it() {
    let unread: [fn(&mut Value); 3] = [
        |it| drop(it.as_object_mut().unwrap().remove("commits")),
        |it| it["commits"]["nodes"] = json!([]),
        |it| it["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["state"] = json!(null),
    ];
    for unread in unread {
        let mut repository = repository("CLEAN", Some("SUCCESS"), &[]);
        unread(&mut repository["pullRequest"]);
        let read = standing(&repository);
        assert_eq!(read.held, Some(Held::ChecksUnread), "{repository}");
        assert!(
            Held::ChecksUnread
                .reason("main")
                .contains("couldn't be read")
        );
    }
}

/// Of more checks than one answer lists, the rest may have failed.
#[test]
fn checks_past_the_first_page_are_said_to_be_unread() {
    let more = |verdict, listed: &[Value]| {
        let mut repository = repository("UNSTABLE", Some(verdict), listed);
        repository["pullRequest"]["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"]
            ["totalCount"] = json!(listed.len() + 3);
        said(&standing(&repository).against)
    };
    let unread = "3 checks weren't read, and may have failed";
    assert_eq!(
        more("FAILURE", &[run("test", "IN_PROGRESS", None, 1)]),
        ["1 check is still running: test", unread]
    );
    let passed = run("test", "COMPLETED", Some("SUCCESS"), 1);
    assert_eq!(more("FAILURE", &[passed]), [unread]);
}

#[test]
fn only_what_was_not_shown_is_new() {
    let failed = |name: &str| Against::FailedCheck(name.into());
    let running = |name: &str| Against::RunningCheck(name.into());
    let mut later = objection("R1");
    later.commits_since = Some(3);
    let shown = [Against::Objection(objection("R1")), running("test")];
    let now = [
        Against::Objection(later),
        Against::Objection(objection("R2")),
        failed("test"),
        running("test"),
    ];
    assert_eq!(
        unseen(&now, &shown),
        [Against::Objection(objection("R2")), failed("test")]
    );
    let many: Vec<_> = ["a", "b", "c", "d", "e"].map(failed).into();
    assert_eq!(said(&many), ["5 checks didn't pass: a, b, c and 2 more"]);
}

#[cfg(feature = "host")]
mod acting {
    use super::*;
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        thread,
    };

    /// GitHub, with one pull request it can merge.
    struct Forge {
        repository: Mutex<Value>,
        /// How many reads it is still working out whether it can be merged.
        unsettled: AtomicUsize,
        /// What it answers a merge.
        merges: Value,
        merged: Mutex<Vec<Vec<String>>>,
    }

    impl Forge {
        fn new(repository: Value) -> Arc<Self> {
            Arc::new(Self {
                repository: Mutex::new(repository),
                unsettled: AtomicUsize::new(0),
                merges: json!({"data": {"mergePullRequest": {"pullRequest": {
                    "id": "PR_1", "state": "MERGED", "updatedAt": "2026-11-02T00:00:00Z",
                    "mergedAt": "2026-11-02T00:00:00Z"}}}}),
                merged: Mutex::default(),
            })
        }

        fn ask(self: &Arc<Self>, request: Request) -> Reply {
            self.asked_at(Instant::now(), request)
        }

        fn asked_at(self: &Arc<Self>, asked: Instant, request: Request) -> Reply {
            GitHubService::new("gh", self.clone()).merging(
                request,
                asked,
                &CancellationToken::new(),
            )
        }

        fn question(self: &Arc<Self>) -> Question {
            self.question_of(None)
        }

        fn question_of(self: &Arc<Self>, shown: Option<String>) -> Question {
            let asked = Asked {
                pull_request: key(),
                shown,
            };
            match self.ask(Request::Ask(asked)) {
                Reply::Question(question) => *question,
                reply => panic!("{reply:?}"),
            }
        }

        fn merge(self: &Arc<Self>, confirmed: Confirmed) -> Reply {
            self.ask(Request::Merge(Box::new(confirmed)))
        }

        fn merges(&self) -> usize {
            self.merged.lock().unwrap().len()
        }

        fn change(&self, change: impl FnOnce(&mut Value)) {
            change(&mut self.repository.lock().unwrap()["pullRequest"]);
        }
    }

    impl ProcessExecutor for Forge {
        fn execute(
            &self,
            command: &CommandSpec,
            _: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let arguments: Vec<String> = command
                .arguments
                .iter()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect();
            let query = arguments
                .iter()
                .find_map(|argument| argument.strip_prefix("query="))
                .unwrap();
            let answer = if query.starts_with("mutation(") {
                assert!(query.contains("{mergePullRequest("), "{query}");
                self.merged.lock().unwrap().push(arguments.clone());
                self.merges.clone()
            } else if query.contains("viewerMergeHeadlineText") {
                json!({"data": {"node": {
                    "mergeHeadline": "Change (#1)",
                    "mergeBody": "Why\n\nCo-Authored-By: Claude <c@example.com>",
                }}})
            } else {
                let mut repository = self.repository.lock().unwrap().clone();
                let left = &self.unsettled;
                if left
                    .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                        left.checked_sub(1)
                    })
                    .is_ok()
                {
                    repository["pullRequest"]["mergeStateStatus"] = "UNKNOWN".into();
                }
                json!({"data": {"viewer": {"login": "me"}, "repository": repository}})
            };
            Ok(ProcessOutput {
                success: true,
                exit_code: Some(0),
                signal: None,
                stdout: format!("HTTP/2.0 200 OK\r\n\r\n{answer}").into_bytes(),
                stderr: Vec::new(),
            })
        }
    }

    fn squash_only(status: &str, verdict: Option<&str>, checks: &[Value]) -> Value {
        let mut repository = repository(status, verdict, checks);
        repository["rebaseMergeAllowed"] = false.into();
        repository
    }

    fn confirmed(question: &Question) -> Confirmed {
        Confirmed {
            pull_request: key(),
            head: question.standing.head.clone(),
            base: question.standing.base.clone(),
            method: question.standing.methods[0],
            message: question.message.clone(),
            despite: question.standing.against.clone(),
        }
    }

    fn failure(reply: Reply) -> String {
        match reply {
            Reply::Failed(reason) => reason,
            reply => panic!("{reply:?}"),
        }
    }

    #[test]
    fn a_ready_pull_request_is_merged_with_the_message_that_was_confirmed() {
        let forge = Forge::new(squash_only("CLEAN", None, &[]));
        // The read that sets GitHub to working it out isn't the answer.
        forge.unsettled.store(2, Ordering::Relaxed);
        let question = forge.question();
        assert_eq!(question.standing.methods, [MergeMethod::Squash]);
        assert_eq!(question.message.as_ref().unwrap().title, "Change (#1)");
        assert_eq!(question.message.as_ref().unwrap().body, "Why");
        assert_eq!(
            question.left_out,
            ["Co-Authored-By: Claude <c@example.com>"]
        );
        assert_eq!(forge.merges(), 0, "asking merges nothing");

        let mut confirmed = confirmed(&question);
        confirmed.message.as_mut().unwrap().body = "Why, in my words".into();
        let Reply::Merged { pull_request, .. } = forge.merge(confirmed) else {
            panic!("it wasn't merged");
        };
        assert_eq!(pull_request.state.0, "MERGED");
        assert_eq!(
            pull_request.merged_at.as_deref(),
            Some("2026-11-02T00:00:00Z")
        );
        let merged = forge.merged.lock().unwrap();
        let [arguments] = merged.as_slice() else {
            panic!("it is asked for once");
        };
        for argument in [
            format!("head={}", commit(HEAD)),
            "method=SQUASH".into(),
            "headline=Change (#1)".into(),
            "body=Why, in my words".into(),
        ] {
            assert!(arguments.contains(&argument), "{argument}: {arguments:?}");
        }
    }

    #[test]
    fn a_rebase_makes_no_commit_to_give_a_message() {
        let forge = Forge::new(repository("CLEAN", None, &[]));
        let question = forge.question();
        assert_eq!(question.message, None);
        assert!(matches!(
            forge.merge(confirmed(&question)),
            Reply::Merged { .. }
        ));
        let merged = forge.merged.lock().unwrap();
        assert!(!merged[0].iter().any(|it| it.starts_with("headline=")));
    }

    #[test]
    fn nothing_is_merged_but_what_the_person_was_shown() {
        type Change = fn(&mut Value);
        let changes: [(&str, Change); 7] = [
            ("other commits", |it| {
                it["headRefOid"] = commit('c').into();
            }),
            ("it now goes into release", |it| {
                it["baseRefName"] = "release".into();
            }),
            ("ann asked for changes", |it| {
                it["latestOpinionatedReviews"]["nodes"] = json!([{
                    "id": "R1", "state": "CHANGES_REQUESTED", "author": {"login": "ann"},
                    "commit": {"oid": commit(HEAD)}}]);
            }),
            ("1 check didn't pass: test", |it| {
                it["commits"] = repository(
                    "UNSTABLE",
                    Some("FAILURE"),
                    &[run("test", "COMPLETED", Some("FAILURE"), 1)],
                )["pullRequest"]["commits"]
                    .clone();
            }),
            ("conflicts with main", |it| {
                it["mergeStateStatus"] = "DIRTY".into();
            }),
            ("draft", |it| {
                it["isDraft"] = true.into();
            }),
            ("already merged", |it| {
                it["state"] = "MERGED".into();
            }),
        ];
        for (expected, change) in changes {
            let forge = Forge::new(squash_only("CLEAN", None, &[]));
            let question = forge.question();
            forge.change(change);
            let reason = failure(forge.merge(confirmed(&question)));
            assert!(reason.contains(expected), "{expected}: {reason}");
            assert_eq!(forge.merges(), 0, "{expected}");
        }
    }

    #[test]
    fn what_stands_against_it_is_merged_despite_only_when_the_person_said_so() {
        let failed = [run("test", "COMPLETED", Some("FAILURE"), 1)];
        let forge = Forge::new(squash_only("UNSTABLE", Some("FAILURE"), &failed));
        let question = forge.question();
        let mut plain = confirmed(&question);
        plain.despite.clear();
        let reason = failure(forge.merge(plain));
        assert!(reason.contains("1 check didn't pass: test"), "{reason}");
        assert_eq!(forge.merges(), 0);
        assert!(matches!(
            forge.merge(confirmed(&question)),
            Reply::Merged { .. }
        ));
    }

    #[test]
    fn right_after_a_push_it_is_merged_only_when_the_person_said_so() {
        let forge = Forge::new(squash_only("CLEAN", None, &[]));
        forge.change(|it| it["updatedAt"] = jiff::Timestamp::now().to_string().into());
        let question = forge.question();
        assert_eq!(question.standing.against, [Against::ChecksMayStart]);
        let mut plain = confirmed(&question);
        plain.despite.clear();
        let reason = failure(forge.merge(plain));
        assert!(reason.contains("checks may still start"), "{reason}");
        assert_eq!(forge.merges(), 0);
        assert!(matches!(
            forge.merge(confirmed(&question)),
            Reply::Merged { .. }
        ));
    }

    #[test]
    fn a_method_the_repository_does_not_allow_or_a_commit_without_a_title_is_refused() {
        let forge = Forge::new(squash_only("CLEAN", None, &[]));
        let question = forge.question();
        let mut rebase = confirmed(&question);
        rebase.method = MergeMethod::Rebase;
        assert!(failure(forge.merge(rebase)).contains("Rebase and merge"));
        let mut untitled = confirmed(&question);
        untitled.message.as_mut().unwrap().title = " ".into();
        assert!(failure(forge.merge(untitled)).contains("title"));
        let mut unsaid = confirmed(&question);
        unsaid.message = None;
        assert!(failure(forge.merge(unsaid)).contains("title"));
        assert_eq!(forge.merges(), 0);
    }

    #[test]
    fn commits_the_person_has_not_seen_stand_against_it() {
        let forge = Forge::new(squash_only("CLEAN", None, &[]));
        let seen = forge.question_of(Some(commit(HEAD)));
        assert!(seen.standing.against.is_empty());
        let unseen = forge.question_of(Some(commit('c')));
        assert_eq!(unseen.standing.against, [Against::NewCommits(commit(HEAD))]);
        assert!(said(&unseen.standing.against)[0].contains("new commits"));
        // Told of them, the person may merge all the same.
        assert!(matches!(
            forge.merge(confirmed(&unseen)),
            Reply::Merged { .. }
        ));
    }

    #[test]
    fn a_merge_that_waited_too_long_is_never_sent() {
        let forge = Forge::new(squash_only("CLEAN", None, &[]));
        let question = forge.question();
        let request = || Request::Merge(Box::new(confirmed(&question)));
        let Some(long_ago) = Instant::now().checked_sub(SEND_WITHIN) else {
            return;
        };
        let reason = failure(forge.asked_at(long_ago, request()));
        assert!(reason.contains("took too long"), "{reason}");
        assert_eq!(forge.merges(), 0);
        assert!(SEND_WITHIN + MERGE_WITHIN < DEADLINE);
    }

    /// The wait for a `gh` place counts too: the time can run out in it.
    #[test]
    fn a_merge_whose_time_ran_out_before_its_turn_is_never_sent() {
        let forge = Forge::new(squash_only("CLEAN", None, &[]));
        let cancellation = CancellationToken::new();
        let mut places: Vec<_> = (0..GH_PROCESS_CONCURRENCY)
            .map(|_| GH_PERMITS.acquire(&cancellation).unwrap())
            .collect();
        let send_by = Instant::now() + Duration::from_millis(100);
        let outcome = thread::scope(|scope| {
            let sent = scope.spawn(|| {
                GitHubService::new("gh", forge.clone()).mutate_within(
                    &key().repository,
                    "mutation($id:ID!){mergePullRequest(input:{pullRequestId:$id}){pullRequest{id}}}",
                    vec![("id", "PR_1".into())],
                    "/mergePullRequest/pullRequest",
                    Some((send_by, MERGE_WITHIN)),
                    &cancellation,
                )
            });
            thread::sleep(send_by.saturating_duration_since(Instant::now()));
            places.clear();
            sent.join().unwrap()
        });
        let Ok(ReviewMutationOutcome::NotApplied { failure }) = outcome else {
            panic!("{outcome:?}");
        };
        assert!(!failure.started);
        assert!(failure.reported_detail().contains("took too long"));
        assert_eq!(forge.merges(), 0);
    }

    /// GitHub itself is told which commit to merge, so one pushed after the
    /// last read is refused there.
    #[test]
    fn a_commit_pushed_at_the_last_moment_is_refused_by_github() {
        let mut forge = Forge::new(squash_only("CLEAN", None, &[]));
        Arc::get_mut(&mut forge).unwrap().merges = json!({
            "data": {"mergePullRequest": null}, "errors": [{"type": "UNPROCESSABLE",
                "message": "Head branch was modified. Review and try the merge again."}]});
        let question = forge.question();
        let reason = failure(forge.merge(confirmed(&question)));
        assert_eq!(
            reason,
            "GitHub refused: Head branch was modified. Review and try the merge again."
        );
        let merged = forge.merged.lock().unwrap();
        let [arguments] = merged.as_slice() else {
            panic!("it is asked for once");
        };
        assert!(arguments.contains(&format!("head={}", commit(HEAD))));
        assert!((arguments.iter()).any(|it| it.contains("expectedHeadOid:$head")));
    }

    #[test]
    fn githubs_refusal_and_its_silence_are_told_apart() {
        let answers = [
            (
                json!({"data": {"mergePullRequest": null}, "errors": [
                    {"type": "UNPROCESSABLE", "message": "Head branch was modified"}]}),
                "GitHub refused: Head branch was modified.",
                false,
            ),
            (
                json!({"data": {"mergePullRequest": null}, "errors": [
                    {"message": "Something went wrong"}]}),
                "It may have merged all the same",
                true,
            ),
        ];
        for (answer, expected, unclear) in answers {
            let mut forge = Forge::new(squash_only("CLEAN", None, &[]));
            Arc::get_mut(&mut forge).unwrap().merges = answer;
            let question = forge.question();
            let reason = match forge.merge(confirmed(&question)) {
                Reply::Failed(reason) if !unclear => reason,
                Reply::Unknown(reason) if unclear => reason,
                reply => panic!("{reply:?}"),
            };
            assert!(reason.contains(expected), "{reason}");
            assert_eq!(forge.merges(), 1, "it is never sent again");
        }
    }
}

use crate::work::CheckState;

use super::*;
use crate::{
    model::WorktreeId,
    pull_request_signals::Signal,
    work::{PullRequestState, Relation},
};
use std::io::Write as _;

mod agents;

fn repo(owner: &str) -> GitHubRepoKey {
    GitHubRepoKey::new("github.com", None, owner, "repo").unwrap()
}

fn key(owner: &str, number: u64) -> PullRequestKeyOrd {
    PullRequestKeyOrd {
        repository: (&repo(owner)).into(),
        number,
    }
}

fn listed(number: u64, branch: &str, state: &str) -> crate::github::PullRequest {
    serde_json::from_value(serde_json::json!({
        "number": number,
        "title": format!("PR {number}"),
        "state": state,
        "isDraft": false,
        "headRefName": branch,
        "headRefOid": "abc",
        "headRepository": {"name": "repo"},
        "headRepositoryOwner": {"login": "me"},
        "baseRefName": "main",
        "updatedAt": "2026-11-01T00:00:00Z",
        "url": format!("https://github.com/me/repo/pull/{number}"),
    }))
    .unwrap()
}

fn worktree(path: &str, branch: &str) -> super::super::scan::Worktree {
    super::super::scan::Worktree {
        id: WorktreeId::new(),
        path: PathBuf::from(path),
        primary: false,
        locked: false,
        created_at_unix_ms: None,
        branch: Some(branch.to_owned()),
        head: None,
        comparison: None,
        dirty: None,
        link: None,
        error: None,
        status_read_at: None,
        status_asked_at: Duration::ZERO,
    }
}

/// A conversation in `/w/app`, whose primary worktree has `main` checked out
/// and whose `.worktrees/feat` worktree has `feat`; the board lists #1 for
/// `feat` and #2, merged, for `old`.
fn facts(directory: &str) -> Facts {
    let mut local = super::super::scan::Local::default();
    local.worktrees = vec![
        worktree("/w/app", "main"),
        worktree("/w/app/.worktrees/feat", "feat"),
    ];
    Facts {
        directory: PathBuf::from(directory),
        project_known: true,
        project: Some(ProjectFacts {
            id: ProjectId::new(),
            git_directory: PathBuf::from("/w/app/.git"),
            snapshot: Some(Arc::new(forge::Snapshot {
                repository: repo("me"),
                remotes: vec![repo("me"), repo("upstream")],
                pull_requests: vec![listed(1, "feat", "OPEN"), listed(2, "old", "MERGED")],
                others: BTreeMap::new(),
                read: None,
                others_read: BTreeMap::new(),
                validator: None,
            })),
            local: Some(Arc::new(local)),
            not_github: false,
            forge_error: None,
            synced_at_unix_ms: Some(1_000),
        }),
    }
}

fn watched(signals: &[(Reference, Relation, bool)]) -> Watched {
    let mut watched = Watched::new();
    for (reference, relation, by_subagent) in signals {
        watched.record(transcript::Found {
            signal: Signal {
                reference: reference.clone(),
                relation: *relation,
                directory: None,
            },
            by_subagent: *by_subagent,
            origin: Default::default(),
        });
    }
    watched
}

fn branch(owner: Option<&str>, name: &str) -> Reference {
    Reference::Branch {
        repository: owner.map(|owner| (&repo(owner)).into()),
        name: name.into(),
    }
}

fn resolved(reference: &Reference, facts: &Facts) -> Option<PullRequestKeyOrd> {
    match resolve(reference, facts, &BTreeMap::new()) {
        Resolved::Key(key) => Some(key),
        _ => None,
    }
}

fn rows(list: &ConversationPullRequests) -> Vec<(u64, Relation, bool, bool)> {
    list.pull_requests
        .iter()
        .map(|row| {
            (
                row.number,
                row.relation,
                row.current_branch,
                row.by_subagent,
            )
        })
        .collect()
}

#[test]
fn references_resolve_through_the_project_s_board() {
    let facts = facts("/w/app");
    // A bare number belongs to the conversation's repository.
    assert_eq!(resolved(&Reference::Number(9), &facts), Some(key("me", 9)));
    // A branch the board lists resolves without asking GitHub.
    assert_eq!(
        resolved(&branch(Some("me"), "feat"), &facts),
        Some(key("me", 1))
    );
    assert_eq!(resolved(&branch(None, "old"), &facts), Some(key("me", 2)));
    // An edit in a worktree points at that worktree's branch, even from a
    // relative path through `..`.
    assert_eq!(
        resolved(
            &Reference::CurrentBranch {
                directory: Some("src/../.worktrees/feat/src".into())
            },
            &facts
        ),
        Some(key("me", 1))
    );
    // A branch the board does not list is asked about, in this repository.
    assert!(matches!(
        resolve(&branch(Some("upstream"), "new"), &facts, &BTreeMap::new()),
        Resolved::Branch { base, head, branch, again: None }
            if base == repo("me") && head == repo("upstream") && branch == "new"
    ));
}

#[test]
fn a_branch_pushed_outside_the_project_s_remotes_is_not_its_pull_request() {
    let facts = facts("/w/app");
    assert!(matches!(
        resolve(&branch(Some("stranger"), "feat"), &facts, &BTreeMap::new()),
        Resolved::Nothing
    ));
    // Nor is anything without a project to resolve it in.
    let outside = Facts {
        directory: PathBuf::from("/elsewhere"),
        project: None,
        project_known: true,
    };
    assert!(matches!(
        resolve(&Reference::Number(1), &outside, &BTreeMap::new()),
        Resolved::Nothing
    ));
    // A fork's URL names its own pull request regardless.
    assert_eq!(
        resolved(&Reference::PullRequest(key("stranger", 4)), &outside),
        Some(key("stranger", 4))
    );
}

#[test]
fn a_branch_known_to_have_no_pull_request_is_not_asked_about_again_soon() {
    let facts = facts("/w/app");
    let mut branches = BTreeMap::new();
    let checked = Instant::now();
    branches.insert(
        ((&repo("me")).into(), "lonely".to_owned()),
        BranchLookup {
            number: None,
            checked,
            failures: 0,
        },
    );
    assert!(matches!(
        resolve(&branch(None, "lonely"), &facts, &branches),
        Resolved::Deferred(due) if due == checked + BRANCH_MISSING_FOR
    ));
    branches.insert(
        ((&repo("me")).into(), "found".to_owned()),
        BranchLookup {
            number: Some(30),
            checked: Instant::now(),
            failures: 0,
        },
    );
    assert!(matches!(
        resolve(&branch(None, "found"), &facts, &branches),
        Resolved::Key(found) if found == key("me", 30)
    ));
    // One GitHub gave no answer about is asked again, after its backoff.
    branches.insert(
        ((&repo("me")).into(), "failing".to_owned()),
        BranchLookup {
            number: None,
            checked,
            failures: 2,
        },
    );
    assert!(matches!(
        resolve(&branch(None, "failing"), &facts, &branches),
        Resolved::Branch { again: Some(due), .. } if due == checked + backoff(2)
    ));
}

#[test]
fn the_list_ranks_worked_on_first_and_marks_the_current_branch() {
    let facts = facts("/w/app/.worktrees/feat");
    let watched = watched(&[
        (
            Reference::PullRequest(key("me", 2)),
            Relation::Mentioned,
            false,
        ),
        (
            Reference::PullRequest(key("other", 7)),
            Relation::Mentioned,
            false,
        ),
        (
            Reference::PullRequest(key("me", 2)),
            Relation::Reviewed,
            false,
        ),
        (branch(None, "feat"), Relation::Pushed, false),
    ]);
    let mut observed = BTreeMap::new();
    observed.insert(
        key("other", 7),
        observed_now(&listed(7, "x", "OPEN"), now_unix_ms(), None),
    );
    let list = assemble(
        &watched,
        Some(&facts),
        &observed,
        &BTreeMap::new(),
        None,
        &BTreeMap::new(),
        &bases::Heads::default(),
    );
    assert_eq!(list.repository, Some(repo("me")));
    assert_eq!(
        rows(&list),
        vec![
            // The branch the conversation is on, which it also pushed.
            (1, Relation::Pushed, true, false),
            (2, Relation::Reviewed, false, false),
            (7, Relation::Mentioned, false, false),
        ]
    );
    let first = &list.pull_requests[0];
    assert_eq!(
        first.pull_request.as_ref().map(|found| found.state),
        Some(PullRequestState::Open)
    );
    assert_eq!(list.pull_requests[2].repository, repo("other"));
}

#[test]
fn rows_use_the_repository_s_own_spelling_and_the_board_s_sync_time() {
    let mut facts = facts("/w/app");
    let project = facts.project.as_mut().unwrap();
    let mut snapshot = (**project.snapshot.as_ref().unwrap()).clone();
    snapshot.repository = GitHubRepoKey::new("github.com", None, "Me", "Repo").unwrap();
    project.snapshot = Some(Arc::new(snapshot));
    let watched = watched(&[(
        Reference::PullRequest(key("me", 1)),
        Relation::Mentioned,
        false,
    )]);
    let first = assemble(
        &watched,
        Some(&facts),
        &BTreeMap::new(),
        &BTreeMap::new(),
        None,
        &BTreeMap::new(),
        &bases::Heads::default(),
    );
    let row = &first.pull_requests[0];
    // The key is kept in one case, but the row names the repository as the
    // board does, so the panel knows it is the conversation's own.
    assert_eq!(Some(&row.repository), first.repository.as_ref());
    // A listed row is as old as the board's sync, so a later pass with
    // nothing new sends the same list.
    assert_eq!(row.observed_at_unix_ms, Some(1_000));
    let second = assemble(
        &watched,
        Some(&facts),
        &BTreeMap::new(),
        &BTreeMap::new(),
        None,
        &BTreeMap::new(),
        &bases::Heads::default(),
    );
    assert_eq!(first.pull_requests, second.pull_requests);
}

#[test]
fn the_current_branch_s_pull_request_is_listed_before_anything_touches_it() {
    let facts = facts("/w/app/.worktrees/feat/src");
    let list = assemble(
        &Watched::new(),
        Some(&facts),
        &BTreeMap::new(),
        &BTreeMap::new(),
        None,
        &BTreeMap::new(),
        &bases::Heads::default(),
    );
    assert_eq!(rows(&list), vec![(1, Relation::CheckedOut, true, false)]);
    // On a branch without one, there is nothing.
    let list = assemble(
        &Watched::new(),
        Some(&self::facts("/w/app")),
        &BTreeMap::new(),
        &BTreeMap::new(),
        None,
        &BTreeMap::new(),
        &bases::Heads::default(),
    );
    assert!(list.pull_requests.is_empty());
}

#[test]
fn an_old_merged_pull_request_of_the_branch_is_listed_only_once_touched() {
    let mut facts = facts("/w/app");
    let project = facts.project.as_mut().unwrap();
    let mut local = (**project.local.as_ref().unwrap()).clone();
    local.worktrees[0].branch = Some("old".into());
    project.local = Some(Arc::new(local));
    let list = assemble(
        &Watched::new(),
        Some(&facts),
        &BTreeMap::new(),
        &BTreeMap::new(),
        None,
        &BTreeMap::new(),
        &bases::Heads::default(),
    );
    assert!(list.pull_requests.is_empty());
    let watched = watched(&[(
        Reference::CurrentBranch { directory: None },
        Relation::Pushed,
        false,
    )]);
    let list = assemble(
        &watched,
        Some(&facts),
        &BTreeMap::new(),
        &BTreeMap::new(),
        None,
        &BTreeMap::new(),
        &bases::Heads::default(),
    );
    assert_eq!(rows(&list), vec![(2, Relation::Pushed, true, false)]);
}

#[test]
fn numbers_appear_only_once_github_says_they_are_pull_requests() {
    let facts = facts("/w/app");
    let watched = watched(&[
        (Reference::Number(40), Relation::Mentioned, false),
        (Reference::Number(41), Relation::Mentioned, false),
        (Reference::Number(42), Relation::Mentioned, false),
        (
            Reference::PullRequest(key("me", 43)),
            Relation::Mentioned,
            false,
        ),
    ]);
    let mut observed = BTreeMap::new();
    observed.insert(
        key("me", 40),
        observed_now(&listed(40, "x", "OPEN"), now_unix_ms(), None),
    );
    observed.insert(
        key("me", 41),
        Observed {
            missing: true,
            checked: Some(Instant::now()),
            ..Observed::default()
        },
    );
    let list = assemble(
        &watched,
        Some(&facts),
        &observed,
        &BTreeMap::new(),
        None,
        &BTreeMap::new(),
        &bases::Heads::default(),
    );
    let mut numbers = rows(&list).into_iter().map(|row| row.0).collect::<Vec<_>>();
    numbers.sort();
    // #41 is an issue and #42 is not known yet; a URL names a pull request
    // even before its state is.
    assert_eq!(numbers, vec![40, 43]);
    let unknown = list
        .pull_requests
        .iter()
        .find(|row| row.number == 43)
        .unwrap();
    assert!(unknown.pull_request.is_none());
    assert!(unknown.observed_at_unix_ms.is_none());
}

#[test]
fn a_bare_number_in_prose_is_the_chat_s_own_only_where_nothing_points_elsewhere() {
    let facts = facts("/w/app");
    let numbered_bare = |number, message: &[&str], numbered| Reference::Bare {
        number,
        message: message
            .iter()
            .map(|owner| RepoKeyOrd::from(&repo(owner)))
            .collect(),
        numbered,
    };
    let bare = |number, message: &[&str]| numbered_bare(number, message, false);
    let watched = watched(&[
        // A tool call named octo's #339, so the report's bare #339 is it.
        (
            Reference::PullRequest(key("octo", 339)),
            Relation::Mentioned,
            false,
        ),
        (bare(339, &[]), Relation::Mentioned, false),
        // A message about octo's pull requests leaves its #40 ambiguous.
        (bare(40, &["octo"]), Relation::Mentioned, false),
        // One naming only the chat's own repository, or none, means its own.
        (bare(41, &["me"]), Relation::Mentioned, false),
        (bare(42, &[]), Relation::Mentioned, false),
        // GitHub says gone's #50 is no pull request, so #50 is the chat's.
        (
            Reference::PullRequest(key("gone", 50)),
            Relation::Mentioned,
            false,
        ),
        (bare(50, &[]), Relation::Mentioned, false),
        // A message naming the chat's own #60 means it, though octo's #60
        // was named elsewhere.
        (
            Reference::PullRequest(key("octo", 60)),
            Relation::Mentioned,
            false,
        ),
        (numbered_bare(60, &["me"], true), Relation::Mentioned, false),
    ]);
    let mut observed = BTreeMap::new();
    for number in [339, 40, 41, 42, 50, 60] {
        observed.insert(
            key("me", number),
            observed_now(&listed(number, "x", "OPEN"), now_unix_ms(), None),
        );
    }
    observed.insert(
        key("gone", 50),
        Observed {
            missing: true,
            checked: Some(Instant::now()),
            ..Observed::default()
        },
    );
    let list = assemble(
        &watched,
        Some(&facts),
        &observed,
        &BTreeMap::new(),
        None,
        &BTreeMap::new(),
        &bases::Heads::default(),
    );
    let mut listed = list
        .pull_requests
        .iter()
        .map(|row| (row.repository.owner.as_str(), row.number))
        .collect::<Vec<_>>();
    listed.sort();
    assert_eq!(
        listed,
        vec![
            ("me", 41),
            ("me", 42),
            ("me", 50),
            ("me", 60),
            ("octo", 60),
            ("octo", 339)
        ]
    );
}

#[test]
fn a_pull_request_is_a_subagents_unless_the_conversation_did_as_much() {
    let facts = facts("/w/app");
    let watched = watched(&[
        (
            Reference::PullRequest(key("me", 5)),
            Relation::Created,
            true,
        ),
        (Reference::Number(5), Relation::Pushed, false),
        (
            Reference::PullRequest(key("me", 6)),
            Relation::Created,
            true,
        ),
        (Reference::Number(6), Relation::Mentioned, false),
        // The same pull request by URL and by its branch is one row.
        (branch(None, "old"), Relation::Pushed, true),
        (
            Reference::PullRequest(key("me", 2)),
            Relation::Pushed,
            false,
        ),
    ]);
    let list = assemble(
        &watched,
        Some(&facts),
        &BTreeMap::new(),
        &BTreeMap::new(),
        None,
        &BTreeMap::new(),
        &bases::Heads::default(),
    );
    let mut found = rows(&list);
    found.sort();
    assert_eq!(
        found,
        vec![
            (2, Relation::Pushed, false, false),
            (5, Relation::Created, false, true),
            (6, Relation::Created, false, true),
        ]
    );
}

#[test]
fn the_list_carries_why_github_could_not_be_asked() {
    let mut facts = facts("/w/app");
    let watched = watched(&[(
        Reference::PullRequest(key("me", 2)),
        Relation::Mentioned,
        false,
    )]);
    let list = assemble(
        &watched,
        Some(&facts),
        &BTreeMap::new(),
        &BTreeMap::new(),
        Some("gh: rate limited".into()),
        &BTreeMap::new(),
        &bases::Heads::default(),
    );
    assert_eq!(list.forge_error.as_deref(), Some("gh: rate limited"));
    // The board's own poll failing says more about the project than a lookup.
    facts.project.as_mut().unwrap().forge_error = Some("gh is not signed in".into());
    let list = assemble(
        &watched,
        Some(&facts),
        &BTreeMap::new(),
        &BTreeMap::new(),
        None,
        &BTreeMap::new(),
        &bases::Heads::default(),
    );
    assert_eq!(list.forge_error.as_deref(), Some("gh is not signed in"));
    // What the board listed is still shown.
    assert!(list.pull_requests[0].pull_request.is_some());
}

#[test]
fn many_mentions_drop_the_oldest_mention_before_any_work() {
    let mut signals = vec![(
        Reference::PullRequest(key("me", 1)),
        Relation::Pushed,
        false,
    )];
    signals.extend((100..100 + REFERENCES as u64 + 5).map(|number| {
        (
            Reference::PullRequest(key("me", number)),
            Relation::Mentioned,
            false,
        )
    }));
    let watched = watched(&signals);
    assert_eq!(watched.references.len(), REFERENCES);
    assert!(
        watched
            .references
            .contains_key(&Reference::PullRequest(key("me", 1)))
    );
    assert!(
        !watched
            .references
            .contains_key(&Reference::PullRequest(key("me", 100)))
    );
}

#[test]
fn failed_lookups_back_off() {
    let mut state = State::default();
    assert!(state.lookup_retry().is_none());
    let error = GitHubError::NoActiveAccount("github.com".into());
    state.failed(&error);
    assert!(state.lookup_retry().is_some());
    assert_eq!(backoff(1), Duration::from_secs(30));
    assert_eq!(backoff(2), Duration::from_secs(60));
    assert_eq!(backoff(40), FINISHED_FOR);
    state.succeeded();
    assert!(state.lookup_retry().is_none());
    // One answer does not say the error is over; the pass does at its end.
    assert!(state.forge_error.is_some());
    state.recovered();
    assert!(state.forge_error.is_none());
}

#[test]
fn lookups_skip_spent_graphql_hosts_without_using_up_the_pass() {
    use crate::repository::{
        CancellationToken, CommandSpec, ProcessExecutor, ProcessFailure, ProcessOutput,
    };

    #[derive(Default)]
    struct Forge(Mutex<Vec<String>>);
    impl ProcessExecutor for Forge {
        fn execute(
            &self,
            command: &CommandSpec,
            _: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            self.0.lock().unwrap().push(
                command
                    .arguments
                    .iter()
                    .map(|argument| argument.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" "),
            );
            Ok(ProcessOutput {
                success: true,
                exit_code: Some(0),
                signal: None,
                stdout: br#"{"data":{"repository":{"p0":null}}}"#.to_vec(),
                stderr: Vec::new(),
            })
        }
    }

    let scope = "conversation-lookups-quota-test";
    let spent = GitHubRepoKey::new("spent-graphql.invalid", None, "owner", "repo").unwrap();
    let rest_spent = GitHubRepoKey::new("spent-rest.invalid", None, "owner", "repo").unwrap();
    let open = GitHubRepoKey::new("open-graphql.invalid", None, "owner", "repo").unwrap();
    let forge = Arc::new(Forge::default());
    let gh = GitHubService::new("gh", forge.clone());
    let work = Handle::idle(Weak::new());
    let view = |repository: &GitHubRepoKey, number| {
        Lookup::PullRequest(PullRequestKeyOrd {
            repository: repository.into(),
            number,
        })
    };

    let published = work.0.conversations.signal.observe();
    let reset = polling::now() + 600;
    let next = polling::with_scope(scope, || {
        for (repository, resource) in [(&spent, "graphql"), (&rest_spent, "core")] {
            polling::failed(
                &repository.authority(),
                &GitHubError::RateLimited {
                    limit: polling::RateLimit::primary(resource, reset),
                },
            );
        }
        let lookups = std::iter::once(Lookup::Branch {
            base: (&spent).into(),
            head: (&spent).into(),
            branch: "next".into(),
        })
        .chain((1..10).map(|number| view(&spent, number)))
        .chain([view(&rest_spent, 1), view(&open, 1)]);
        work.run_lookups(&gh, lookups.map(|lookup| (Relation::Edited, lookup)))
    });
    assert_eq!(next.reset, Some(reset + 1));
    assert_eq!(next.wait_for(), Some(crate::host::work::PAUSED_WAKE));

    let commands = forge.0.lock().unwrap();
    assert_eq!(commands.len(), 2);
    assert!(commands[0].contains("spent-rest.invalid"));
    assert!(commands[1].contains("open-graphql.invalid"));
    let state = work.conversations();
    assert_eq!(
        state.observed.len(),
        2,
        "a skipped lookup changes no observation"
    );
    assert!(state.branches.is_empty());
    assert!(
        state.lookup_retry().is_none(),
        "rate limits do not start an outage backoff"
    );
    assert!(state.reported_error().unwrap().contains("Retrying at"));
    drop(state);

    // The spent quota is published once: asking again while it lasts has
    // nothing new to say, so the threads do not keep waking each other.
    let signal = &work.0.conversations.signal;
    let told = signal.observe();
    assert_ne!(told, published);
    polling::with_scope(scope, || {
        work.run_lookups(&gh, [(Relation::Edited, view(&spent, 1))])
    });
    assert_eq!(signal.observe(), told);
}

/// A failure ends the pass, so a branch that always fails is asked about
/// after everything else, as a pull request that does is.
#[test]
fn a_branch_that_fails_does_not_hold_up_the_rest() {
    let forge = Arc::new(BatchForge::default());
    let gh = GitHubService::new("gh", forge.clone());
    let work = Handle::idle(Weak::new());
    let slow = || Lookup::Branch {
        base: (&repo("me")).into(),
        head: (&repo("me")).into(),
        branch: "slow".into(),
    };
    let ask = |lookups: Vec<(Relation, Lookup)>| {
        polling::with_scope("conversation-failed-branch-test", || {
            work.run_lookups(&gh, lookups)
        })
    };
    let conversation = TerminalId::new();
    let chat = watched(&[
        (branch(None, "slow"), Relation::Pushed, false),
        (
            Reference::PullRequest(key("me", 20)),
            Relation::Mentioned,
            false,
        ),
    ]);
    work.conversations().watched.insert(conversation, chat);
    let facts = BTreeMap::from([(conversation, Some(Arc::new(facts("/w/app"))))]);
    let due = || work.conversations().due_lookups(&[conversation], &facts);
    // Asked first, as the conversation's own, it ends the pass.
    ask(due().0);
    assert_eq!(work.conversations().lookup_failures(&slow()), 1);
    assert!(work.conversations().observed.is_empty());
    // Once its wait is over, it goes after what has not failed.
    for lookup in work.conversations().branches.values_mut() {
        lookup.checked -= backoff(1);
    }
    ask(due().0);
    let state = work.conversations();
    assert!(state.observed[&key("me", 20)].pull_request.is_some());
    assert_eq!(state.lookup_failures(&slow()), 2);
    drop(state);

    // Another's answer ends neither its wait nor the report of its failure,
    // as no row says it went unanswered.
    ask(vec![(
        Relation::Mentioned,
        Lookup::PullRequest(key("me", 21)),
    )]);
    let (lookups, again) = due();
    assert!(lookups.is_empty() && again.is_some());
    assert!(work.conversations().lookup_retry().is_none());
    assert!(work.conversations().forge_error.is_some());

    // A quota spent and renewed meanwhile leaves the failure to report.
    let failure = work.conversations().reported_error();
    work.conversations().limited = Some("spent".into());
    assert_eq!(
        work.conversations().reported_error().as_deref(),
        Some("spent")
    );
    ask(vec![(
        Relation::Mentioned,
        Lookup::PullRequest(key("me", 22)),
    )]);
    assert_eq!(work.conversations().reported_error(), failure);

    // GitHub answering a listing again does.
    work.listing_recovered();
    assert!(due().0 == [(Relation::Pushed, slow())]);
}

#[test]
fn a_new_rate_limit_ends_an_outage_but_a_near_reset_backs_off() {
    use crate::repository::{
        CancellationToken, CommandSpec, ProcessExecutor, ProcessFailure, ProcessOutput,
    };

    struct Rejected(u64);
    impl ProcessExecutor for Rejected {
        fn execute(
            &self,
            _: &CommandSpec,
            _: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            Ok(ProcessOutput {
                success: false,
                exit_code: Some(1),
                signal: None,
                stdout: Vec::new(),
                stderr: format!(
                    "GraphQL: API rate limit already exceeded\nX-RateLimit-Remaining: 0\nX-RateLimit-Resource: graphql\nX-RateLimit-Reset: {}\n",
                    self.0,
                ).into_bytes(),
            })
        }
    }

    for (authority, seconds) in [("normal-reset.invalid", 600), ("near-reset.invalid", 1)] {
        let reset = polling::now() + seconds;
        let gh = GitHubService::new("gh", Arc::new(Rejected(reset)));
        let repository = GitHubRepoKey::new(authority, None, "owner", "repo").unwrap();
        let key = PullRequestKeyOrd {
            repository: (&repository).into(),
            number: 1,
        };
        let work = Handle::idle(Weak::new());
        let outage = GitHubError::NoActiveAccount(authority.into());
        work.conversations().failed(&outage);
        work.conversations().failed(&outage);

        let next = polling::with_scope("conversation-rate-limit-reply-test", || {
            work.run_lookups(&gh, [(Relation::Edited, Lookup::PullRequest(key.clone()))])
        });
        let state = work.conversations();
        if seconds == 1 {
            assert_eq!(state.failures, 3);
            assert_eq!(state.observed[&key].failures, 1);
            assert_eq!(next.deadline, state.lookup_retry());
            assert_eq!(next.reset, None);
        } else {
            assert_eq!(state.failures, 0);
            assert!(!state.observed.contains_key(&key));
            assert_eq!(next.deadline, None);
            assert_eq!(next.reset, Some(reset + 1));
        }
    }
}

/// Answers every asked number as a merged pull request, open from 500, but
/// 13, which names nothing, 14, whose answer is another pull request's, and
/// those from 900, which are issues, open below 950; and every branch `bN` as
/// pull request N's, any other as none's, but fails a request that asks about
/// `slow`. GitHub can't resolve a repository owned by `ghost`.
#[derive(Default)]
struct BatchForge(Mutex<Vec<String>>);

impl crate::repository::ProcessExecutor for BatchForge {
    fn execute(
        &self,
        command: &crate::repository::CommandSpec,
        _: &crate::repository::CancellationToken,
    ) -> Result<crate::repository::ProcessOutput, crate::repository::ProcessFailure> {
        let arguments = command
            .arguments
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        self.0.lock().unwrap().push(arguments.join(" "));
        let owner = arguments
            .iter()
            .find_map(|argument| argument.strip_prefix("owner="))
            .unwrap_or("me");
        let checks = arguments
            .iter()
            .any(|argument| argument.contains("contexts("));
        let pull_request = |number: u64| {
            let rollup = if checks {
                serde_json::json!({"state": "SUCCESS", "contexts": {
                    "totalCount": 1, "pageInfo": {"hasNextPage": false},
                    "nodes": [{"__typename": "CheckRun", "name": "unit",
                               "status": "COMPLETED", "conclusion": "SUCCESS"}],
                }})
            } else {
                serde_json::Value::Null
            };
            serde_json::json!({
                "__typename": "PullRequest",
                "number": number, "title": format!("PR {number}"),
                "state": if number >= 500 { "OPEN" } else { "MERGED" },
                "commits": {"nodes": [{"commit": {"statusCheckRollup": rollup}}]},
                "isDraft": false, "headRefName": format!("b{number}"), "headRefOid": "abc",
                "baseRefName": "main", "updatedAt": "2026-11-01T00:00:00Z",
                "url": format!("https://github.com/{owner}/repo/pull/{number}"),
                "headRepository": {"name": "repo", "owner": {"login": owner}},
                "headRepositoryOwner": {"login": owner},
            })
        };
        if arguments.iter().any(|argument| argument.ends_with("=slow")) {
            return Ok(crate::repository::ProcessOutput {
                success: false,
                exit_code: Some(1),
                signal: None,
                stdout: Vec::new(),
                stderr: b"HTTP 502".to_vec(),
            });
        }
        let stdout = if owner == "ghost" {
            serde_json::json!({
                "data": {"repository": null},
                "errors": [{"type": "NOT_FOUND", "path": ["repository"],
                            "message": "Could not resolve to a Repository with the name 'ghost/repo'."}],
            })
        } else {
            let mut repository = serde_json::Map::new();
            let mut errors = Vec::new();
            for (name, number) in arguments
                .iter()
                .filter_map(|argument| argument.split_once('='))
                .filter(|(name, _)| name.starts_with('p') && name[1..].parse::<u8>().is_ok())
            {
                let number = number.parse::<u64>().unwrap();
                if number == 13 {
                    errors.push(
                        serde_json::json!({"type": "NOT_FOUND", "path": ["repository", name]}),
                    );
                    repository.insert(name.into(), serde_json::Value::Null);
                } else if number == 14 {
                    repository.insert(name.into(), pull_request(41));
                } else if number >= 900 {
                    let open = number < 950;
                    repository.insert(
                        name.into(),
                        serde_json::json!({
                            "__typename": "Issue",
                            "number": number, "title": format!("Issue {number}"),
                            "state": if open { "OPEN" } else { "CLOSED" },
                            "stateReason": if open { None } else { Some("NOT_PLANNED") },
                            "updatedAt": "2026-11-02T00:00:00Z",
                            "url": format!("https://github.com/{owner}/repo/issues/{number}"),
                            "author": {"login": "reporter"},
                        }),
                    );
                } else {
                    repository.insert(name.into(), pull_request(number));
                }
            }
            for (name, branch) in arguments
                .iter()
                .filter_map(|argument| argument.split_once('='))
                .filter(|(name, _)| name.starts_with('b') && name[1..].parse::<u8>().is_ok())
            {
                let nodes = branch
                    .strip_prefix('b')
                    .and_then(|number| number.parse().ok())
                    .map(pull_request)
                    .into_iter()
                    .collect::<Vec<_>>();
                repository.insert(name.into(), serde_json::json!({ "nodes": nodes }));
            }
            let mut body = serde_json::json!({"data": {"repository": repository}});
            if !errors.is_empty() {
                body["errors"] = errors.into();
            }
            body
        };
        let success = stdout.get("errors").is_none();
        Ok(crate::repository::ProcessOutput {
            success,
            exit_code: Some(i32::from(!success)),
            signal: None,
            stdout: stdout.to_string().into_bytes(),
            stderr: Vec::new(),
        })
    }
}

#[test]
fn mentioned_pull_requests_are_read_in_one_request_per_repository() {
    let forge = Arc::new(BatchForge::default());
    let gh = GitHubService::new("gh", forge.clone());
    let work = Handle::idle(Weak::new());
    let lookups = [(Relation::Pushed, Lookup::PullRequest(key("me", 7)))]
        .into_iter()
        .chain(
            (10..30).map(|number| (Relation::Mentioned, Lookup::PullRequest(key("me", number)))),
        );
    polling::with_scope("conversation-batched-mentions-test", || {
        work.run_lookups(&gh, lookups)
    });

    let commands = forge.0.lock().unwrap();
    assert_eq!(commands.len(), 2, "{commands:#?}");
    // What the conversation worked on is read first, and with its checks.
    assert!(commands[0].contains("contexts(") && commands[0].contains("p0=7"));
    assert!(commands[1].contains("query CagentsNumbered("));
    assert!(!commands[1].contains("contexts("));
    let state = work.conversations();
    assert_eq!(state.observed.len(), 21);
    assert!(state.observed[&key("me", 13)].missing);
    // An answer that isn't of the number asked waits as a failed read does.
    let unreadable = &state.observed[&key("me", 14)];
    assert!(unreadable.pull_request.is_none() && !unreadable.missing);
    assert_eq!(unreadable.failures, 1);
    assert!(unreadable.refresh_at(false).unwrap() > Instant::now());
    for number in (10..30).filter(|&number| number != 13 && number != 14) {
        let read = &state.observed[&key("me", number)];
        assert_eq!(
            read.pull_request.as_ref().unwrap().state,
            PullRequestState::Merged
        );
        assert!(read.observed_at_unix_ms.is_some());
    }
    assert!(state.forge_error.is_none());
    assert!(state.failed.is_none());
}

/// A message that lists more pull requests than one batch asks about has
/// every one of them read, most recent first, not just the newest batch's
/// worth, so none stays plain text beside its linked neighbours.
#[test]
fn every_mention_kept_is_read_however_many_there_are() {
    // As many as a conversation keeps, which takes more than one pass's reads;
    // #1 and #2 are on the board already, and ask nothing.
    let mentioned = (1..=REFERENCES as u64).collect::<Vec<u64>>();
    let watched = watched(
        &mentioned
            .iter()
            .map(|&number| {
                (
                    Reference::PullRequest(key("me", number)),
                    Relation::Mentioned,
                    false,
                )
            })
            .collect::<Vec<_>>(),
    );
    let conversation = TerminalId::new();
    let facts = BTreeMap::from([(conversation, Some(Arc::new(facts("/w/app"))))]);
    let work = Handle::idle(Weak::new());
    work.conversations().watched.insert(conversation, watched);
    let due = || work.conversations().due_lookups(&[conversation], &facts).0;
    let numbers = |lookups: &[(Relation, Lookup)]| {
        lookups
            .iter()
            .map(|(_, lookup)| match lookup {
                Lookup::PullRequest(key) => key.number,
                Lookup::Branch { .. } => panic!("only pull requests are named"),
            })
            .collect::<Vec<_>>()
    };
    let lookups = due();
    let mut asked = numbers(&lookups);
    // The most recently mentioned are asked about first.
    assert_eq!(asked.first(), Some(&(REFERENCES as u64)));
    asked.sort_unstable();
    assert_eq!(asked, mentioned[2..]);

    let forge = Arc::new(BatchForge::default());
    let gh = GitHubService::new("gh", forge.clone());
    let next = polling::with_scope("conversation-every-mention-test", || {
        work.run_lookups(&gh, lookups)
    });
    // A pass reads as many batches as its budget allows, and comes back soon
    // for the rest.
    assert_eq!(forge.0.lock().unwrap().len(), LOOKUPS_PER_PASS);
    assert!(
        next.deadline
            .is_some_and(|due| due <= Instant::now() + TICK)
    );
    let rest = due();
    assert_eq!(rest.len(), asked.len() - LOOKUPS_PER_PASS * 50);
    polling::with_scope("conversation-every-mention-test", || {
        work.run_lookups(&gh, rest)
    });
    let commands = forge.0.lock().unwrap();
    assert_eq!(commands.len(), asked.len().div_ceil(50), "{commands:#?}");
    assert!(
        commands
            .iter()
            .all(|command| command.contains("query CagentsNumbered("))
    );
    drop(commands);
    let state = work.conversations();
    for number in &asked {
        let read = &state.observed[&key("me", *number)];
        // The forge says #13 is no pull request and can't read #14.
        assert!(
            read.pull_request.is_some() || matches!(number, 13 | 14),
            "#{number}"
        );
    }
    drop(state);
    // Each is now read, and none is due again yet.
    assert!(due().is_empty());
}

/// What each request asks: whether it lists checks, and how many numbers or
/// branches it asks about.
fn asked(forge: &BatchForge) -> Vec<(bool, usize, usize)> {
    let commands = forge.0.lock().unwrap();
    commands
        .iter()
        .map(|command| {
            (
                command.contains("contexts("),
                command.matches(":issueOrPullRequest(").count(),
                command.matches(":pullRequests(").count(),
            )
        })
        .collect()
}

/// A coordinator works on dozens of pull requests and branches at once, which
/// used to take a request each, and one each a minute while they stayed open.
#[test]
fn many_worked_on_pull_requests_and_branches_take_a_few_requests() {
    let forge = Arc::new(BatchForge::default());
    let gh = GitHubService::new("gh", forge.clone());
    let work = Handle::idle(Weak::new());
    let conversation = TerminalId::new();
    // Eleven open and one merged, which only GitHub knows, and the branches of
    // nineteen more.
    let mut signals = (501..=511)
        .chain([30])
        .map(|number| {
            (
                Reference::PullRequest(key("me", number)),
                Relation::Created,
                false,
            )
        })
        .collect::<Vec<_>>();
    signals.extend(
        (600..619).map(|number| (branch(None, &format!("b{number}")), Relation::Pushed, false)),
    );
    work.conversations()
        .watched
        .insert(conversation, watched(&signals));
    let facts = BTreeMap::from([(conversation, Some(Arc::new(facts("/w/app"))))]);
    let requests = || {
        let lookups = work.conversations().due_lookups(&[conversation], &facts).0;
        polling::with_scope("conversation-many-worked-on-test", || {
            work.run_lookups(&gh, lookups)
        });
        let requests = asked(&forge);
        forge.0.lock().unwrap().clear();
        requests
    };
    assert_eq!(requests(), [(true, 10, 0), (true, 2, 0), (false, 0, 19)]);
    let checks = |number| {
        let state = work.conversations();
        state.observed[&key("me", number)].detail.checks.clone()
    };
    assert_eq!(checks(501).len(), 1);
    // The pull requests the branches named are read with their checks next.
    assert!(checks(600).is_empty());
    assert_eq!(requests(), [(true, 10, 0), (true, 9, 0)]);
    assert_eq!(checks(600).len(), 1);
    assert!(requests().is_empty());

    // A minute later the open ones are read again, and once #30's time comes,
    // it goes with what shows no checks.
    for read in work.conversations().observed.values_mut() {
        read.checked = read.checked.and_then(|at| at.checked_sub(FINISHED_FOR));
    }
    let again = requests();
    assert_eq!(
        again.iter().map(|(_, numbers, _)| numbers).sum::<usize>(),
        31
    );
    assert!(again.contains(&(false, 1, 0)), "{again:?}");
    assert_eq!(again.len(), 4);
}

/// Branches in a repository GitHub can't resolve wait out their own backoff,
/// without an outage that would hold up the rest.
#[test]
fn branches_in_a_repository_github_cannot_resolve_wait_alone() {
    let forge = Arc::new(BatchForge::default());
    let gh = GitHubService::new("gh", forge.clone());
    let work = Handle::idle(Weak::new());
    let lost = || Lookup::Branch {
        base: (&repo("ghost")).into(),
        head: (&repo("ghost")).into(),
        branch: "b9".into(),
    };
    polling::with_scope("conversation-missing-branch-repository-test", || {
        work.run_lookups(
            &gh,
            [
                (Relation::Pushed, lost()),
                (Relation::Mentioned, Lookup::PullRequest(key("me", 20))),
            ],
        )
    });
    let state = work.conversations();
    assert_eq!(state.lookup_failures(&lost()), 1);
    assert!(state.observed[&key("me", 20)].pull_request.is_some());
    assert!(state.failed.is_none() && state.forge_error.is_none());
}

/// A placeholder such as `ghost/repo#5` names a repository GitHub can't
/// resolve: its numbers name no pull request, as `gh pr view` used to say,
/// without failing the pass or holding up any other lookup.
#[test]
fn mentions_in_a_repository_github_cannot_resolve_are_missing() {
    let forge = Arc::new(BatchForge::default());
    let gh = GitHubService::new("gh", forge.clone());
    let work = Handle::idle(Weak::new());
    let lookups = [5, 6]
        .map(|number| {
            (
                Relation::Mentioned,
                Lookup::PullRequest(key("ghost", number)),
            )
        })
        .into_iter()
        .chain([(Relation::Mentioned, Lookup::PullRequest(key("me", 20)))]);
    polling::with_scope("conversation-missing-repository-test", || {
        work.run_lookups(&gh, lookups)
    });
    assert_eq!(forge.0.lock().unwrap().len(), 2);
    let state = work.conversations();
    assert!(state.observed[&key("ghost", 5)].missing);
    assert!(state.observed[&key("ghost", 6)].missing);
    assert!(state.observed[&key("me", 20)].pull_request.is_some());
    assert!(state.failed.is_none() && state.forge_error.is_none());
}

/// Mentions in many repositories take one request each, which wait for what
/// the conversation worked on.
#[test]
fn what_was_worked_on_is_read_before_mentions_in_many_repositories() {
    let forge = Arc::new(BatchForge::default());
    let gh = GitHubService::new("gh", forge.clone());
    let work = Handle::idle(Weak::new());
    let conversation = TerminalId::new();
    let signals = ["a", "b", "c", "d", "e"]
        .map(|owner| (owner, 20, Relation::Mentioned))
        .into_iter()
        .chain([7, 8, 9, 10, 11].map(|number| ("me", number, Relation::Pushed)))
        .map(|(owner, number, relation)| {
            (Reference::PullRequest(key(owner, number)), relation, false)
        })
        .collect::<Vec<_>>();
    work.conversations()
        .watched
        .insert(conversation, watched(&signals));
    let facts = BTreeMap::from([(conversation, Some(Arc::new(facts("/w/app"))))]);
    let lookups = work.conversations().due_lookups(&[conversation], &facts).0;
    polling::with_scope("conversation-crowded-mentions-test", || {
        work.run_lookups(&gh, lookups)
    });
    assert_eq!(
        asked(&forge),
        [(true, 5, 0), (false, 1, 0), (false, 1, 0), (false, 1, 0)]
    );
}

/// One pull request or branch can fail the request it shares, so those that
/// failed together are asked in smaller groups until it is alone.
#[test]
fn what_keeps_failing_comes_to_be_asked_alone() {
    let mut state = State::default();
    let sizes = |state: &State, relation, count: u64| {
        let lookups =
            (0..count).map(|index| (relation, Lookup::PullRequest(key("me", 100 + index))));
        state
            .requests(lookups)
            .into_iter()
            .map(|request| match request.asked {
                Asked::Numbers { numbers, .. } => numbers.len(),
                Asked::Branches(branches) => branches.len(),
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(sizes(&state, Relation::Pushed, 10), [10]);
    assert_eq!(sizes(&state, Relation::Mentioned, 50), [50]);
    for (failures, worked_on, mentioned) in [(1, 2, 12), (2, 1, 3), (3, 1, 1), (40, 1, 1)] {
        for number in 100..150 {
            state
                .observed
                .entry(key("me", number))
                .or_default()
                .failures = failures;
        }
        assert_eq!(sizes(&state, Relation::Pushed, 10)[0], worked_on);
        assert_eq!(sizes(&state, Relation::Mentioned, 50)[0], mentioned);
    }
}

/// A branch's answer is of the pull request too, which an earlier read may
/// have missed, but one read since it last changed keeps its checks.
#[test]
fn a_branchs_answer_replaces_only_what_says_less() {
    let forge = Arc::new(BatchForge::default());
    let gh = GitHubService::new("gh", forge.clone());
    let work = Handle::idle(Weak::new());
    let read = |updated: &str| {
        let mut found = listed(503, "b503", "OPEN");
        found.updated_at = updated.into();
        found.title = "Read before".into();
        observed_now(&found, 1, None)
    };
    work.conversations().observed.extend([
        (
            key("me", 501),
            Observed {
                failures: 3,
                checked: Some(Instant::now()),
                ..Observed::default()
            },
        ),
        (
            key("me", 502),
            // Read once, then said to be missing, as when access lapses.
            Observed {
                missing: true,
                ..read("2026-11-01T00:00:00Z")
            },
        ),
        (key("me", 503), read("2026-11-01T00:00:00Z")),
        (key("me", 504), read("2026-10-01T00:00:00Z")),
    ]);
    let lookups = [501, 502, 503, 504].map(|number| {
        (
            Relation::Pushed,
            Lookup::Branch {
                base: (&repo("me")).into(),
                head: (&repo("me")).into(),
                branch: format!("b{number}"),
            },
        )
    });
    polling::with_scope("conversation-branch-answer-test", || {
        work.run_lookups(&gh, lookups)
    });
    let state = work.conversations();
    for (number, replaced) in [(501, true), (502, true), (503, false), (504, true)] {
        let read = &state.observed[&key("me", number)];
        assert!(!read.missing && read.failures == 0);
        // What was replaced is still to be read with its checks.
        assert_eq!(read.checked.is_none(), replaced, "#{number}");
        let title = &read.pull_request.as_ref().unwrap().title;
        assert_eq!(*title == format!("PR {number}"), replaced, "{title}");
    }
}

/// What failed before is asked apart from the rest, so one that keeps failing
/// takes nothing beside it down.
#[test]
fn what_failed_before_is_asked_apart() {
    let forge = Arc::new(BatchForge::default());
    let gh = GitHubService::new("gh", forge.clone());
    let work = Handle::idle(Weak::new());
    work.conversations().observed.insert(
        key("me", 7),
        Observed {
            checked: Some(Instant::now() - Duration::from_secs(3600)),
            failures: 2,
            ..Observed::default()
        },
    );
    let lookups = [
        (Relation::Pushed, Lookup::PullRequest(key("me", 8))),
        (Relation::Mentioned, Lookup::PullRequest(key("me", 20))),
        (Relation::Pushed, Lookup::PullRequest(key("me", 7))),
    ];
    polling::with_scope("conversation-failed-worked-on-test", || {
        work.run_lookups(&gh, lookups)
    });
    let commands = forge.0.lock().unwrap();
    assert_eq!(commands.len(), 3, "{commands:#?}");
    for (command, number) in commands.iter().zip([8, 20, 7]) {
        assert!(command.contains(&format!("p0={number}")), "{command}");
    }
}

/// A number too large to ask about names no pull request, but asks
/// nothing, so it says nothing of whether GitHub has recovered.
#[test]
fn an_unaskable_number_does_not_end_an_outage() {
    let forge = Arc::new(BatchForge::default());
    let gh = GitHubService::new("gh", forge.clone());
    let work = Handle::idle(Weak::new());
    let failed_at = Instant::now();
    {
        let mut state = work.conversations();
        state.failures = 3;
        state.failed = Some(failed_at);
    }
    let too_large = key("me", u64::from(u32::MAX));
    polling::with_scope("conversation-unaskable-test", || {
        work.run_lookups(
            &gh,
            [(Relation::Mentioned, Lookup::PullRequest(too_large.clone()))],
        )
    });
    assert!(forge.0.lock().unwrap().is_empty());
    let state = work.conversations();
    assert!(state.observed[&too_large].missing);
    assert_eq!((state.failures, state.failed), (3, Some(failed_at)));
}

#[test]
fn reads_no_watch_names_are_kept_up_to_a_limit_newest_first() {
    let mut state = State::default();
    let now = Instant::now();
    for number in 0..KEPT_OBSERVED as u64 + 10 {
        let mut read = observed_now(&listed(number, "b", "MERGED"), 1, None);
        read.checked = Some(now + Duration::from_millis(number));
        state.observed.insert(key("me", number), read);
    }
    state.prune_caches();
    assert_eq!(state.observed.len(), KEPT_OBSERVED);
    assert!(!state.observed.contains_key(&key("me", 9)));
    assert!(state.observed.contains_key(&key("me", 10)));
}

/// A transcript file in a directory owned by its test.
struct Transcript {
    path: PathBuf,
    _directory: tempfile::TempDir,
}

impl Transcript {
    fn new(name: &str) -> Self {
        let directory = tempfile::Builder::new()
            .prefix(&format!("cagents-conversations-{name}-"))
            .tempdir()
            .unwrap();
        Self {
            path: directory.path().join("transcript.jsonl"),
            _directory: directory,
        }
    }

    fn append(&self, text: &str) {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }
}

fn mention(number: u64) -> String {
    format!(
        "{}\n",
        serde_json::json!({"type": "user", "message": {"content":
            format!("See https://github.com/me/repo/pull/{number}")}})
    )
}

fn numbers(watched: &Watched) -> Vec<u64> {
    watched
        .references
        .keys()
        .filter_map(|reference| match reference {
            Reference::PullRequest(key) => Some(key.number),
            _ => None,
        })
        .collect()
}

fn located(path: &Path) -> Source {
    Source::Located(Located {
        format: Format::Claude,
        directory: PathBuf::from("/w/app"),
        transcript: path.to_owned(),
        earlier: Vec::new(),
        lacks_earlier: false,
        subagents: Some(path.with_extension("").join("subagents")),
    })
}

#[test]
fn a_transcript_is_read_as_it_grows_one_whole_line_at_a_time() {
    let file = Transcript::new("grows");
    let mut watched = Watched::new();
    watched.source = located(&file.path);
    read(&mut watched);
    assert!(matches!(
        watched.coverage,
        TranscriptCoverage::Unavailable { .. }
    ));

    file.append(&mention(1));
    let second = mention(2);
    let (head, tail) = second.split_at(20);
    file.append(head);
    read(&mut watched);
    // A line still being written is not read yet.
    assert_eq!(numbers(&watched), vec![1]);
    assert_eq!(watched.coverage, TranscriptCoverage::Complete);

    file.append(tail);
    read(&mut watched);
    assert_eq!(numbers(&watched), vec![1, 2]);

    // A subagent's transcript is found beside it.
    let subagents = file.path.with_extension("").join("subagents");
    std::fs::create_dir_all(&subagents).unwrap();
    std::fs::write(subagents.join("agent-a.jsonl"), mention(3)).unwrap();
    std::fs::write(subagents.join("notes.txt"), mention(4)).unwrap();
    read(&mut watched);
    assert_eq!(numbers(&watched), vec![1, 2, 3]);
    assert!(watched.references[&Reference::PullRequest(key("me", 3))].by_subagent);
}

#[test]
fn a_replaced_or_truncated_transcript_is_read_again_from_its_start() {
    let file = Transcript::new("replaced");
    file.append(&mention(1));
    file.append(&mention(2));
    let mut watched = Watched::new();
    watched.source = located(&file.path);
    read(&mut watched);
    assert_eq!(numbers(&watched), vec![1, 2]);

    // Rewritten shorter in place.
    std::fs::write(&file.path, mention(5)).unwrap();
    read(&mut watched);
    assert_eq!(numbers(&watched), vec![1, 2, 5]);

    // Replaced by a new file of the same length.
    let replacement = file.path.with_extension("new");
    std::fs::write(&replacement, mention(6)).unwrap();
    std::fs::rename(&replacement, &file.path).unwrap();
    read(&mut watched);
    assert_eq!(numbers(&watched), vec![1, 2, 5, 6]);
}

#[test]
fn a_long_transcript_is_read_from_its_newest_part_and_says_so() {
    let file = Transcript::new("long");
    // One line of padding longer than the first read, then a mention.
    let padding = format!(
        "{}\n",
        serde_json::json!({"type": "user", "message": {"content":
            format!("https://github.com/me/repo/pull/9 {}", "x".repeat(FIRST_READ as usize))}})
    );
    file.append(&padding);
    file.append(&mention(7));
    let mut watched = Watched::new();
    watched.source = located(&file.path);
    // The backlog is read a pass at a time.
    for _ in 0..(FIRST_READ / READ_PER_PASS + 2) {
        read(&mut watched);
    }
    // The cut-off line is skipped rather than read from its middle.
    assert_eq!(numbers(&watched), vec![7]);
    assert_eq!(watched.coverage, TranscriptCoverage::Partial);
}

#[test]
fn a_codex_thread_taken_back_to_an_earlier_message_keeps_its_work_before_it() {
    let [parent, thread, edited] = [1, 2, 3].map(|n| format!("01a1b0ba-e200-7000-8000-{n:012}"));
    let home = tempfile::tempdir().unwrap();
    let day = home
        .path()
        .canonicalize()
        .unwrap()
        .join("sessions/2026/11/06");
    std::fs::create_dir_all(&day).unwrap();
    let path = |ids: &str| day.join(format!("rollout-2026-11-06T12-00-00-{ids}.jsonl"));
    let starts = |thread: &str, base: serde_json::Value| {
        let meta = serde_json::json!({"type": "session_meta",
            "payload": {"id": thread, "history_base": base}});
        format!("{meta}\n")
    };
    let says = |text: &str| {
        let message = serde_json::json!({"type": "response_item", "payload": {"type": "message",
            "role": "user", "content": [{"type": "input_text", "text": text}]}});
        format!("{message}\n")
    };
    let mentions = |number: u64| says(&format!("See https://github.com/me/repo/pull/{number}"));
    let base = |rollout: &str, kept: &str| {
        serde_json::json!({"thread_id": rollout, "end_ordinal_exclusive": 3,
            "end_byte_offset": kept.len()})
    };
    // A fork, whose parent's work is its parent's.
    let before_fork = starts(&parent, serde_json::Value::Null) + &mentions(9);
    std::fs::write(path(&parent), &before_fork).unwrap();
    // More than one pass reads.
    let kept = starts(&thread, base(&parent, &before_fork))
        + &mentions(1)
        + &says(&"x".repeat(READ_PER_PASS as usize));
    std::fs::write(path(&thread), format!("{kept}{}", mentions(2))).unwrap();
    let transcript = path(&format!("{thread}_{edited}"));
    std::fs::write(
        &transcript,
        starts(&thread, base(&thread, &kept)) + &mentions(3),
    )
    .unwrap();

    let open = || {
        let mut watched = Watched::new();
        watched.source =
            Source::Located(Located::codex(PathBuf::from("/w/app"), transcript.clone()));
        read(&mut watched);
        watched
    };
    let mut watched = open();
    // In the order it was done, so that the newest work counts as such.
    assert_eq!(numbers(&watched), vec![1]);
    assert_eq!(watched.coverage, TranscriptCoverage::Pending);
    read(&mut watched);
    assert_eq!(numbers(&watched), vec![1, 3]);
    assert_eq!(watched.coverage, TranscriptCoverage::Complete);

    std::fs::remove_file(path(&thread)).unwrap();
    let watched = open();
    assert_eq!(numbers(&watched), vec![3]);
    assert_eq!(watched.coverage, TranscriptCoverage::Partial);
}

#[test]
fn an_over_long_line_is_skipped_without_making_the_list_partial() {
    let file = Transcript::new("image");
    // Longer than a line may be, such as an attached image; it spans reads
    // and also fits in one, and either way is skipped whole.
    for length in [MAX_LINE + 1, READ_PER_PASS as usize + 1] {
        file.append(&format!(
            "{}\n",
            serde_json::json!({"type": "user", "message": {"content":
                format!("https://github.com/me/repo/pull/9 {}", "x".repeat(length))}})
        ));
    }
    file.append(&mention(8));
    let mut watched = Watched::new();
    watched.source = located(&file.path);
    for _ in 0..4 {
        read(&mut watched);
    }
    assert_eq!(numbers(&watched), vec![8]);
    assert_eq!(watched.coverage, TranscriptCoverage::Complete);
}

#[test]
fn a_codex_search_that_finds_nothing_waits_longer_each_time() {
    assert_eq!(search_backoff(1), Duration::from_secs(5));
    assert_eq!(search_backoff(2), Duration::from_secs(10));
    assert_eq!(search_backoff(5), Duration::from_secs(80));
    assert_eq!(search_backoff(6), Duration::from_secs(120));
    assert_eq!(search_backoff(u32::MAX), Duration::from_secs(120));
}

#[test]
fn work_on_the_current_branch_stays_with_that_branch_after_a_switch() {
    let mut watched = Watched::new();
    let push = |directory: Option<&str>| transcript::Found {
        signal: Signal {
            reference: Reference::CurrentBranch {
                directory: directory.map(str::to_owned),
            },
            relation: Relation::Pushed,
            directory: None,
        },
        by_subagent: false,
        origin: Default::default(),
    };
    watched.apply(
        Scanned {
            found: vec![push(None), push(Some(".worktrees/feat"))],
            coverage: TranscriptCoverage::Complete,
            caught_up: false,
        },
        Some(&facts("/w/app")),
        &Places::default(),
    );
    assert_eq!(
        watched.references.keys().cloned().collect::<Vec<_>>(),
        vec![branch(None, "feat"), branch(None, "main")]
    );
}

/// Claude Code's shell stays where a `cd` took it, and each line of its
/// transcript names the directory it was in.
#[test]
fn work_done_after_a_cd_is_credited_to_where_it_was_done() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().canonicalize().unwrap();
    for checkout in ["app", "app/.worktrees/feat", "other", "unknown"] {
        let git = root.join(checkout).join(".git");
        std::fs::create_dir_all(&git).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/any\n").unwrap();
    }
    std::fs::write(
        root.join("app/.worktrees/feat/.git/commondir"),
        "../../../.git\n",
    )
    .unwrap();
    std::os::unix::fs::symlink(root.join("app"), root.join("link")).unwrap();
    let at = |name: &str| root.join(name).to_str().unwrap().to_owned();
    let mut facts = facts(&at("app"));
    let project = facts.project.as_mut().unwrap();
    project.git_directory = root.join("app/.git");
    Arc::make_mut(project.local.as_mut().unwrap()).worktrees = vec![
        worktree(&at("app"), "main"),
        worktree(&at("app/.worktrees/feat"), "feat"),
    ];
    let read = |reference: Reference, ran_in: &str, went: Option<&str>| {
        let (reference, directory) = match reference {
            Reference::CurrentBranch { .. } => (
                Reference::CurrentBranch {
                    directory: went.map(str::to_owned),
                },
                None,
            ),
            other => (other, went.map(str::to_owned)),
        };
        let found = vec![transcript::Found {
            signal: Signal {
                reference,
                relation: Relation::Updated,
                directory,
            },
            by_subagent: false,
            origin: transcript::Origin {
                directory: Some(at(ran_in)),
                ..Default::default()
            },
        }];
        let places = Places::of(&found, &facts, |git| {
            (git == root.join("other/.git")).then(|| (&repo("other")).into())
        });
        let mut watched = Watched::new();
        watched.apply(
            Scanned {
                found,
                coverage: TranscriptCoverage::Complete,
                caught_up: false,
            },
            Some(&facts),
            &places,
        );
        watched.references.into_keys().collect::<Vec<_>>()
    };
    let current = || Reference::CurrentBranch { directory: None };
    let number = || Reference::Number(12);
    let feat = [branch(None, "feat")];
    assert_eq!(read(current(), "app", None), [branch(None, "main")]);
    assert_eq!(read(current(), "app/.worktrees/feat", None), feat);
    assert_eq!(read(current(), "link/.worktrees/feat", None), feat);
    assert_eq!(read(current(), "app", Some(".worktrees/feat")), feat);
    assert_eq!(read(number(), "app/.worktrees/feat", None), [number()]);
    // A removed worktree's number is the repository's that held it.
    assert_eq!(read(number(), "app/.worktrees/gone", None), [number()]);
    let others = [Reference::PullRequest(key("other", 12))];
    assert_eq!(read(number(), "other", None), others);
    assert_eq!(read(number(), "app", Some("../other")), others);
    // The board can't say which repository's #12 this is.
    assert!(read(number(), "unknown", None).is_empty());
}

#[test]
fn edited_worktrees_are_listed_most_recent_first_and_outside_ones_dropped() {
    let mut watched = Watched::new();
    let edit = |directory: &str, by_subagent: bool| transcript::Found {
        signal: Signal {
            reference: Reference::CurrentBranch {
                directory: Some(directory.to_owned()),
            },
            relation: Relation::Edited,
            directory: None,
        },
        by_subagent,
        origin: Default::default(),
    };
    watched.apply(
        Scanned {
            found: vec![
                edit("/w/app/src", false),
                edit("/w/app/.worktrees/feat/src/deep", true),
                edit("/elsewhere/project", false),
                edit(".worktrees/feat", true),
            ],
            coverage: TranscriptCoverage::Complete,
            caught_up: false,
        },
        Some(&facts("/w/app")),
        &Places::default(),
    );
    let mut facts = facts("/w/app");
    let local = Arc::make_mut(facts.project.as_mut().unwrap().local.as_mut().unwrap());
    let feature = &mut local.worktrees[1];
    feature.created_at_unix_ms = Some(1_000);
    feature.head = Some(crate::work::Head {
        oid: "abc".into(),
        committed_at_unix_ms: Some(2_000),
    });
    feature.dirty = Some(crate::work::Dirty {
        paths: 1,
        conflicted: 0,
        newest_modified_at_unix_ms: Some(3_000),
    });
    let list = assemble(
        &watched,
        Some(&facts),
        &BTreeMap::new(),
        &BTreeMap::new(),
        None,
        &BTreeMap::new(),
        &bases::Heads::default(),
    );
    assert_eq!(
        list.worktrees
            .iter()
            .map(|worktree| (
                worktree.path.to_str().unwrap(),
                worktree.branch.as_deref(),
                worktree.by_subagent
            ))
            .collect::<Vec<_>>(),
        vec![
            ("/w/app/.worktrees/feat", Some("feat"), true),
            ("/w/app", Some("main"), false),
        ]
    );
    assert_eq!(list.worktrees[0].last_activity_unix_ms, Some(3_000));
    assert_eq!(list.worktrees[1].last_activity_unix_ms, None);
    // The feat branch heads #1, which editing it worked on, so the row shows
    // the worktree; main heads nothing.
    assert!(
        list.pull_requests
            .iter()
            .any(|row| row.number == 1 && row.relation == Relation::Edited)
    );
    assert_eq!(
        list.worktrees
            .iter()
            .map(|worktree| worktree.pull_request)
            .collect::<Vec<_>>(),
        vec![Some(1), None]
    );
    // Editing a directory again is the newest edit, by the conversation
    // itself this time.
    watched.apply(
        Scanned {
            found: vec![edit("/w/app", false), edit("/w/app/.worktrees/feat", false)],
            coverage: TranscriptCoverage::Complete,
            caught_up: false,
        },
        Some(&facts),
        &Places::default(),
    );
    let list = assemble(
        &watched,
        Some(&facts),
        &BTreeMap::new(),
        &BTreeMap::new(),
        None,
        &BTreeMap::new(),
        &bases::Heads::default(),
    );
    assert_eq!(
        list.worktrees
            .iter()
            .map(|worktree| (worktree.path.to_str().unwrap(), worktree.by_subagent))
            .collect::<Vec<_>>(),
        vec![("/w/app/.worktrees/feat", false), ("/w/app", false)]
    );
}

/// A run's page is read long after the work: another run may have switched the
/// checkout to its own branch, and a worktree may be gone.
#[test]
fn work_read_later_is_not_credited_to_what_is_checked_out_since() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    let head = root.join(".git/HEAD");
    std::fs::write(&head, "ref: refs/heads/feat\n").unwrap();
    let switched = std::time::UNIX_EPOCH + Duration::from_secs(10_000);
    std::fs::File::options()
        .write(true)
        .open(&head)
        .unwrap()
        .set_modified(switched)
        .unwrap();
    let mut facts = facts(root.to_str().unwrap());
    let project = facts.project.as_mut().unwrap();
    let local = Arc::make_mut(project.local.as_mut().unwrap());
    local.worktrees = vec![worktree(root.to_str().unwrap(), "feat")];
    let found = |directory: &str, relation, at_unix_ms| transcript::Found {
        signal: Signal {
            reference: Reference::CurrentBranch {
                directory: Some(directory.to_owned()),
            },
            relation,
            directory: None,
        },
        by_subagent: false,
        origin: transcript::Origin {
            at_unix_ms: Some(at_unix_ms),
            ..Default::default()
        },
    };
    let read = |found: Vec<transcript::Found>| {
        let mut watched = Watched::new();
        let places = Places::of(&found, &facts, |_| None);
        watched.apply(
            Scanned {
                found,
                coverage: TranscriptCoverage::Complete,
                caught_up: false,
            },
            Some(&facts),
            &places,
        );
        (
            watched.references.keys().cloned().collect::<Vec<_>>(),
            edited(&watched, facts.project.as_ref().unwrap()).len(),
        )
    };
    let feat = || vec![branch(None, "feat")];
    let switched = 10_000_000;
    // Done once the branch was checked out, it is that branch's.
    assert_eq!(
        read(vec![found("src", Relation::Edited, switched + 1)]),
        (feat(), 1)
    );
    // Done before, it was another's, though the files were edited here.
    assert_eq!(
        read(vec![found("src", Relation::Edited, switched - 1)]),
        (Vec::new(), 1)
    );
    // A command may have switched to the branch itself.
    assert_eq!(
        read(vec![found("src", Relation::Pushed, switched - 1)]).0,
        feat()
    );
    assert_eq!(
        read(vec![found("src", Relation::Pushed, 1)]).0,
        Vec::<Reference>::new()
    );
    // A removed worktree is not the checkout around it.
    assert_eq!(
        read(vec![
            found(".worktrees/gone/src", Relation::Edited, switched + 1),
            found(".worktrees/gone", Relation::Pushed, switched + 1),
        ]),
        (Vec::new(), 0)
    );
}

#[test]
fn an_edit_is_not_the_surrounding_checkouts_once_its_worktree_is_removed() {
    let mut facts = facts("/w/app");
    let mut watched = Watched::new();
    let directory = Path::new("/w/app/.worktrees/feat/src");
    let project = facts.project.as_mut().unwrap();
    let depth = project
        .worktree(directory)
        .map(|worktree| worktree.path.components().count());
    watched.edited_in(directory.to_owned(), false, depth);
    assert_eq!(edited(&watched, project).len(), 1);
    let local = Arc::make_mut(project.local.as_mut().unwrap());
    local
        .worktrees
        .retain(|worktree| worktree.branch.as_deref() != Some("feat"));
    assert!(edited(&watched, project).is_empty());
}

#[test]
fn an_edit_stays_with_the_pull_request_it_was_made_for_and_not_with_a_reused_name() {
    // A worktree has `old` checked out at `oid`; #2 heads `old` at `abc`
    // and is `state`.
    let facts_at = |oid: &str, state: &str| {
        let mut facts = facts("/w/app");
        let project = facts.project.as_mut().unwrap();
        let mut snapshot = (**project.snapshot.as_ref().unwrap()).clone();
        snapshot.pull_requests = vec![listed(1, "feat", "OPEN"), listed(2, "old", state)];
        project.snapshot = Some(Arc::new(snapshot));
        let mut local = (**project.local.as_ref().unwrap()).clone();
        let mut reused = worktree("/w/app/.worktrees/old", "old");
        reused.head = Some(crate::work::Head {
            oid: oid.to_owned(),
            committed_at_unix_ms: None,
        });
        local.worktrees.push(reused);
        project.local = Some(Arc::new(local));
        facts
    };
    let edit = |watched: &mut Watched, facts: &Facts| {
        watched.apply(
            Scanned {
                found: vec![transcript::Found {
                    signal: Signal {
                        reference: Reference::CurrentBranch {
                            directory: Some(".worktrees/old/src".to_owned()),
                        },
                        relation: Relation::Edited,
                        directory: None,
                    },
                    by_subagent: false,
                    origin: Default::default(),
                }],
                coverage: TranscriptCoverage::Complete,
                caught_up: false,
            },
            Some(facts),
            &Places::default(),
        );
    };
    let list = |watched: &mut Watched, facts: &Facts| {
        watched.pin_edits(Some(facts), &BTreeMap::new(), &BTreeMap::new());
        assemble(
            watched,
            Some(facts),
            &BTreeMap::new(),
            &BTreeMap::new(),
            None,
            &BTreeMap::new(),
            &bases::Heads::default(),
        )
    };
    let edited_two = |list: &ConversationPullRequests| {
        list.pull_requests
            .iter()
            .any(|row| row.number == 2 && row.relation == Relation::Edited)
    };

    // Editing #2's branch while it is open is work on #2, and stays so once
    // it merges and the worktree moves past it.
    let mut watched = Watched::new();
    let open = facts_at("abc", "OPEN");
    edit(&mut watched, &open);
    assert!(edited_two(&list(&mut watched, &open)));
    let moved_on = facts_at("def", "MERGED");
    let after = list(&mut watched, &moved_on);
    assert!(edited_two(&after), "the merged pull request lost its edit");
    // The worktree is no longer #2's branch, so it is listed on its own.
    assert_eq!(after.worktrees[0].pull_request, None);

    // The name reused after the merge is new work: no #2 row.
    let mut watched = Watched::new();
    edit(&mut watched, &moved_on);
    let list_now = list(&mut watched, &moved_on);
    assert!(!edited_two(&list_now));
    assert_eq!(
        list_now
            .worktrees
            .iter()
            .map(|worktree| (worktree.path.to_str().unwrap(), worktree.pull_request))
            .collect::<Vec<_>>(),
        vec![("/w/app/.worktrees/old", None)]
    );

    // Still at the merged commit, it is #2's branch.
    let mut watched = Watched::new();
    let at_merge = facts_at("abc", "MERGED");
    edit(&mut watched, &at_merge);
    let list_now = list(&mut watched, &at_merge);
    assert!(edited_two(&list_now));
    assert_eq!(list_now.worktrees[0].pull_request, Some(2));
}

#[test]
fn edits_stay_with_their_merged_pull_request_after_a_restart_without_the_worktree() {
    use super::super::holders::tests::{
        Daemon, FIRST, SECOND, append, called, git, list, pull_request, stamp, unmerged,
    };
    let mut daemon = Daemon::new();
    daemon.checked_out_since(1);
    // The first edits `fix/login` before #7 merges, the second after.
    let chats = [(FIRST, 5), (SECOND, 15)].map(|(conversation, minute)| {
        let chat = daemon.open(Provider::Claude, conversation);
        append(
            &daemon.claude(conversation),
            &called(
                minute,
                &daemon.root.join("app"),
                "Edit",
                serde_json::json!({"file_path": daemon.login().join("login.rs")}),
                serde_json::json!({"content": "", "is_error": false}),
            ),
        );
        daemon.turn(chat);
        chat
    });
    git(
        &daemon.root.join("app"),
        &["worktree", "remove", "--force", "../login"],
    );
    daemon.restart();
    // The name was used again, for #9.
    list(
        &daemon.work,
        &daemon.repository(),
        vec![
            unmerged(9, "me", "fix/login"),
            pull_request(
                7,
                "me",
                "fix/login",
                serde_json::json!({
                    "state": "MERGED", "mergedAt": stamp(10), "closedAt": stamp(10),
                }),
            ),
        ],
    );

    let edited = chats.map(|chat| {
        let delivery = Arc::new(DeliveryQueue::new(1, 16));
        daemon
            .work
            .watch_conversation(&daemon.host, 1, chat, Arc::downgrade(&delivery))
            .unwrap();
        daemon
            .work
            .conversation_pass(&daemon.host, &mut files::Watches::new(|| {}));
        rows(
            daemon.work.conversations().watched[&chat]
                .sent
                .as_ref()
                .unwrap(),
        )
    });
    assert_eq!(
        edited,
        [
            vec![(7, Relation::Edited, false, false)],
            vec![(9, Relation::Edited, false, false)],
        ]
    );
}

#[test]
fn a_saved_edit_s_branch_is_asked_about_when_the_board_lists_no_pull_request_of_it() {
    let mut facts = facts("/w/app");
    let project = facts.project.as_mut().unwrap();
    let mut snapshot = (**project.snapshot.as_ref().unwrap()).clone();
    snapshot.pull_requests.clear();
    project.snapshot = Some(Arc::new(snapshot));
    let facts = Arc::new(facts);
    let merged_at = 1_795_478_400_000;
    let mut watched = Watched::new();
    watched.saved = Some(saved::Edits::of(
        vec![super::super::store::Touch {
            target: "/w/app/.git:old".to_owned(),
            relation: Relation::Edited,
            at_unix_ms: merged_at - 1,
            by_subagent: true,
        }],
        "/w/app/.git:",
    ));
    watched.facts = Some((0, Some(facts.clone())));
    let conversation = TerminalId::new();
    let mut state = State::default();
    state.watched.insert(conversation, watched);
    let asked = |state: &State| {
        let facts = BTreeMap::from([(conversation, Some(facts.clone()))]);
        state.due_lookups(&[conversation], &facts).0
    };
    let base = RepoKeyOrd::from(&repo("me"));
    assert!(
        asked(&state)
            == vec![(
                Relation::Edited,
                Lookup::Branch {
                    base: base.clone(),
                    head: base.clone(),
                    branch: "old".to_owned(),
                },
            )]
    );

    // GitHub's answer is kept for it, and lists the pull request.
    let mut old = listed(2, "old", "MERGED");
    old.merged_at = Some("2026-11-24T00:00:00Z".to_owned());
    state
        .observed
        .insert(key("me", 2), observed_now(&old, merged_at, None));
    state.branches.insert(
        (base, "old".to_owned()),
        BranchLookup {
            number: Some(2),
            checked: Instant::now(),
            failures: 0,
        },
    );
    // Reads that no watch names go once there are too many.
    state.watched.get_mut(&conversation).unwrap().watchers = BTreeMap::from([(1, Weak::new())]);
    state.prune_caches();
    assert!(asked(&state).is_empty());
    let list = assemble(
        &state.watched[&conversation],
        Some(&facts),
        &state.observed,
        &state.branches,
        None,
        &BTreeMap::new(),
        &bases::Heads::default(),
    );
    assert_eq!(rows(&list), vec![(2, Relation::Edited, false, true)]);
}

/// A checkout of `old` in its own worktree, at `oid` committed at
/// `committed_at`, `ahead` commits past the default branch.
struct Checkout {
    oid: &'static str,
    committed_at: u64,
    ahead: u32,
}

/// #2, merged at 2026-11-24T00:00:00Z, heads `old` at `pr_head`; the
/// conversation pushed `old` from its worktree and edited there. `contained`
/// is the scan's answer that `pr_head` contains the checkout's commit.
fn merged_branch_list(
    checkout: Checkout,
    pr_head: &str,
    contained: bool,
) -> ConversationPullRequests {
    let mut facts = facts("/w/app");
    let project = facts.project.as_mut().unwrap();
    let mut snapshot = (**project.snapshot.as_ref().unwrap()).clone();
    let mut old = listed(2, "old", "MERGED");
    old.head_ref_oid = pr_head.to_owned();
    old.merged_at = Some("2026-11-24T00:00:00Z".to_owned());
    old.closed_at = old.merged_at.clone();
    snapshot.pull_requests = vec![listed(1, "feat", "OPEN"), old];
    project.snapshot = Some(Arc::new(snapshot));
    let mut local = (**project.local.as_ref().unwrap()).clone();
    let mut worktree = worktree("/w/app/.worktrees/old", "old");
    worktree.head = Some(crate::work::Head {
        oid: checkout.oid.to_owned(),
        committed_at_unix_ms: Some(checkout.committed_at),
    });
    worktree.comparison = Some(crate::work::Comparison {
        base: "main".to_owned(),
        ahead: checkout.ahead,
        behind: 3,
    });
    local.worktrees.push(worktree);
    if contained {
        local
            .ancestry
            .insert((checkout.oid.to_owned(), pr_head.to_owned()), true);
    }
    project.local = Some(Arc::new(local));
    let mut watched = Watched::new();
    let found = |reference: Reference, relation: Relation| transcript::Found {
        signal: Signal {
            reference,
            relation,
            directory: None,
        },
        by_subagent: true,
        origin: Default::default(),
    };
    watched.apply(
        Scanned {
            found: vec![
                found(
                    Reference::CurrentBranch {
                        directory: Some(".worktrees/old/src".to_owned()),
                    },
                    Relation::Edited,
                ),
                found(branch(None, "old"), Relation::Pushed),
            ],
            coverage: TranscriptCoverage::Complete,
            caught_up: false,
        },
        Some(&facts),
        &Places::default(),
    );
    watched.pin_edits(Some(&facts), &BTreeMap::new(), &BTreeMap::new());
    assemble(
        &watched,
        Some(&facts),
        &BTreeMap::new(),
        &BTreeMap::new(),
        None,
        &BTreeMap::new(),
        &bases::Heads::default(),
    )
}

#[test]
fn a_worktree_shows_on_its_merged_pull_request_after_github_moved_its_head() {
    // Its row and where its worktree is shown, which is on that row or not.
    let shown = |list: ConversationPullRequests| {
        (
            list.pull_requests
                .iter()
                .filter(|row| row.number == 2)
                .map(|row| row.relation)
                .collect::<Vec<_>>(),
            list.worktrees
                .iter()
                .map(|worktree| worktree.pull_request)
                .collect::<Vec<_>>(),
        )
    };
    const BEFORE: u64 = 1_763_942_400_000 + 365 * 86_400_000 - 3_600_000;
    const AFTER: u64 = BEFORE + 2 * 3_600_000;
    let one_row = (vec![Relation::Pushed], vec![Some(2)]);
    let apart = (vec![Relation::Pushed], vec![None]);
    let own = |oid, committed_at| Checkout {
        oid,
        committed_at,
        ahead: 1,
    };

    // The default branch was merged into it on GitHub before it landed:
    // its head contains the worktree's, which settles it whenever that was
    // committed.
    assert_eq!(
        shown(merged_branch_list(own("local", AFTER), "merged-main", true)),
        one_row
    );
    // Rebased and pushed from elsewhere, then merged: GitHub's head no
    // longer contains the worktree's commits, all made before it merged.
    assert_eq!(
        shown(merged_branch_list(own("local", BEFORE), "rebased", false)),
        one_row
    );

    // A commit made after it merged is new work on a reused name.
    assert_eq!(
        shown(merged_branch_list(own("new", AFTER), "rebased", false)),
        apart
    );
    // So is the name made again from the default branch, which the merged
    // head contains, with nothing committed on it yet.
    let from_main = Checkout {
        oid: "main",
        committed_at: BEFORE,
        ahead: 0,
    };
    assert_eq!(
        shown(merged_branch_list(from_main, "merged-main", true)),
        apart
    );
}

#[test]
fn edited_directories_are_bounded_by_recency() {
    let mut watched = Watched::new();
    for index in 0..EDITED_DIRECTORIES + 8 {
        watched.edited_in(PathBuf::from(format!("/w/app/{index}")), false, None);
    }
    assert_eq!(watched.edited.len(), EDITED_DIRECTORIES);
    assert!(!watched.edited.contains_key(Path::new("/w/app/0")));
    assert!(
        watched
            .edited
            .contains_key(&PathBuf::from(format!("/w/app/{}", EDITED_DIRECTORIES + 7)))
    );
}

#[test]
fn a_pull_request_row_carries_its_changes_and_every_check_as_it_ended() {
    let mut found = listed(9, "feat", "OPEN");
    found.additions = Some(12);
    found.deletions = Some(3);
    found.status_check_rollup = serde_json::from_value(serde_json::json!([
        {"__typename": "CheckRun", "name": "test", "workflowName": "CI",
         "status": "COMPLETED", "conclusion": "SUCCESS",
         "detailsUrl": "https://github.com/me/repo/runs/1"},
        {"__typename": "CheckRun", "name": "docs", "workflowName": "CI",
         "status": "COMPLETED", "conclusion": "SKIPPED"},
        {"__typename": "CheckRun", "name": "deploy", "workflowName": "Release",
         "status": "COMPLETED", "conclusion": "CANCELLED"},
        {"__typename": "CheckRun", "name": "lint", "workflowName": "CI",
         "status": "IN_PROGRESS"},
        {"__typename": "StatusContext", "context": "ci/legacy", "state": "FAILURE",
         "targetUrl": "https://ci.invalid/1"},
    ]))
    .unwrap();
    let detail = Detail::of(&found);
    assert_eq!(
        detail.diff,
        Some(DiffStat {
            additions: 12,
            deletions: 3
        })
    );
    assert_eq!(
        detail
            .checks
            .iter()
            .map(|check| (check.state, check.workflow.as_str(), check.name.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (CheckState::Failed, "", "ci/legacy"),
            (CheckState::Pending, "CI", "lint"),
            (CheckState::Cancelled, "Release", "deploy"),
            (CheckState::Passed, "CI", "test"),
            (CheckState::Skipped, "CI", "docs"),
        ]
    );
    // A check without its own page links to the pull request.
    assert_eq!(detail.checks[1].url, "https://github.com/me/repo/pull/9");
}

#[test]
fn an_edited_worktree_counts_its_changed_paths_and_takes_its_measured_lines() {
    let mut facts = facts("/w/app");
    let project = facts.project.as_mut().unwrap();
    let mut local = (**project.local.as_ref().unwrap()).clone();
    local.worktrees[0].dirty = Some(crate::work::Dirty {
        paths: 3,
        conflicted: 0,
        newest_modified_at_unix_ms: Some(5),
    });
    project.local = Some(Arc::new(local));
    let mut watched = Watched::new();
    watched.edited_in(PathBuf::from("/w/app/src"), false, None);
    watched.edited_in(PathBuf::from("/w/app/.worktrees/feat"), false, None);
    let list = assemble(
        &watched,
        Some(&facts),
        &BTreeMap::new(),
        &BTreeMap::new(),
        None,
        &BTreeMap::new(),
        &bases::Heads::default(),
    );
    let counted = |list: &ConversationPullRequests| {
        list.worktrees
            .iter()
            .map(|worktree| {
                (
                    worktree.path.to_str().unwrap().to_owned(),
                    (worktree.changed_paths, worktree.diff),
                )
            })
            .collect::<BTreeMap<_, _>>()
    };
    // The scan has not read the linked worktree's status yet.
    assert_eq!(
        counted(&list),
        BTreeMap::from([
            ("/w/app".to_owned(), (Some(3), None)),
            ("/w/app/.worktrees/feat".to_owned(), (None, None)),
        ])
    );
    let project = facts.project.as_ref().unwrap();
    let main = &project.local.as_ref().unwrap().worktrees[0];
    let measured = BTreeMap::from([(
        PathBuf::from("/w/app"),
        Measured {
            fingerprint: Fingerprint::of(main),
            diff: Some(DiffStat {
                additions: 7,
                deletions: 2,
            }),
        },
    )]);
    let list = assemble(
        &watched,
        Some(&facts),
        &BTreeMap::new(),
        &BTreeMap::new(),
        None,
        &measured,
        &bases::Heads::default(),
    );
    assert_eq!(
        counted(&list)["/w/app"],
        (
            Some(3),
            Some(DiffStat {
                additions: 7,
                deletions: 2
            })
        )
    );
    // Any change to its status, such as another edit's time, is a new
    // fingerprint and so is measured again.
    let mut edited = main.clone();
    edited.dirty.as_mut().unwrap().newest_modified_at_unix_ms = Some(6);
    assert!(!measured[&main.path].fingerprint.matches(&edited));
    let mut recreated = main.clone();
    recreated.created_at_unix_ms = Some(7);
    assert!(!measured[&main.path].fingerprint.matches(&recreated));
}

#[test]
fn closing_the_inspector_keeps_its_diff_until_the_watch_expires() {
    let host = crate::host::service::test_host();
    let handle = Handle::idle(Arc::downgrade(&host));
    let conversation = TerminalId::new();
    let facts = Arc::new(facts("/w/app"));
    let edited = PathBuf::from("/w/app/.worktrees/feat");
    let worktree = facts.project.as_ref().unwrap().worktree(&edited).unwrap();
    let fingerprint = Fingerprint::of(worktree);
    let diff = Some(DiffStat {
        additions: 7,
        deletions: 2,
    });
    let expiry = {
        let mut state = handle.conversations();
        let mut watched = Watched::new();
        watched.edited_in(edited.clone(), false, None);
        watched.facts = Some((0, Some(facts.clone())));
        watched.stop_watching(Instant::now());
        let expiry = watched.unwatched_until();
        state.watched.insert(conversation, watched);
        state
            .measured
            .insert(edited.clone(), Measured { fingerprint, diff });
        expiry
    };
    let mut files = files::Watches::new(|| {});
    assert_eq!(handle.conversation_pass(&host, &mut files).deadline, expiry);
    {
        let mut state = handle.conversations();
        let list = assemble(
            &state.watched[&conversation],
            Some(&facts),
            &state.observed,
            &state.branches,
            None,
            &state.measured,
            &bases::Heads::default(),
        );
        assert_eq!(list.worktrees[0].diff, diff);
        state
            .watched
            .get_mut(&conversation)
            .unwrap()
            .unwatched_since = Some(Instant::now() - KEPT_UNWATCHED);
    }
    handle.conversation_pass(&host, &mut files);
    assert!(handle.conversations().measured.is_empty());
}

#[test]
fn a_conversation_with_no_transcript_yet_reads_as_complete_once_looked_for() {
    let mut watched = Watched::new();
    // Before any read, nothing is known.
    assert_eq!(watched.coverage, TranscriptCoverage::Pending);
    // A read of a conversation whose transcript is not there yet finds all
    // of nothing, rather than staying on its way forever.
    read(&mut watched);
    assert_eq!(watched.source, Source::Pending);
    assert_eq!(watched.coverage, TranscriptCoverage::Complete);
    assert!(watched.references.is_empty());
}

#[test]
fn a_list_confirms_emptiness_after_reading_a_known_transcript_and_resolving_its_references() {
    let mut watched = Watched::new();
    let mut facts = facts("/outside");
    let assemble_list =
        |watched: &Watched, facts: &Facts, observed: &BTreeMap<PullRequestKeyOrd, Observed>| {
            assemble(
                watched,
                Some(facts),
                observed,
                &BTreeMap::new(),
                None,
                &BTreeMap::new(),
                &bases::Heads::default(),
            )
        };
    let mut observed = BTreeMap::new();
    read(&mut watched);
    assert_eq!(
        assemble_list(&watched, &facts, &observed).transcript,
        TranscriptCoverage::Complete
    );

    let file = Transcript::new("empty-references");
    watched.source = located(&file.path);
    watched.located_id = Some("session".into());
    file.append(r#"{"type":"user","message":{"content":"No references here."}}"#);
    read(&mut watched);
    assert_eq!(
        assemble_list(&watched, &facts, &observed).transcript,
        TranscriptCoverage::Complete
    );

    file.append("\n");
    read(&mut watched);
    let empty = TranscriptCoverage::Empty { partial: false };
    assert_eq!(assemble_list(&watched, &facts, &observed).transcript, empty);

    file.append("{\"type\":\"user\",\"message\":{\"content\":\"See #9.\"}}\n");
    read(&mut watched);
    let pending = assemble_list(&watched, &facts, &observed);
    assert!(pending.pull_requests.is_empty() && pending.issues.is_empty());
    assert_eq!(pending.transcript, TranscriptCoverage::Complete);
    observed.insert(
        key("me", 9),
        Observed {
            missing: true,
            checked: Some(Instant::now()),
            ..Observed::default()
        },
    );
    assert_eq!(assemble_list(&watched, &facts, &observed).transcript, empty);

    let project = facts.project.as_mut().unwrap();
    project.local = None;
    assert_eq!(
        assemble_list(&watched, &facts, &observed).transcript,
        TranscriptCoverage::Complete
    );
    let project = facts.project.as_mut().unwrap();
    project.snapshot = None;
    project.not_github = true;
    let outside = assemble_list(&watched, &facts, &observed);
    assert_eq!(outside.transcript, empty);
    assert!(outside.repository.is_none());

    facts.project_known = false;
    facts.project = None;
    assert_eq!(
        assemble_list(&watched, &facts, &observed).transcript,
        TranscriptCoverage::Complete
    );
    facts.project_known = true;

    std::fs::remove_file(&file.path).unwrap();
    read(&mut watched);
    assert_eq!(
        assemble_list(&watched, &facts, &observed).transcript,
        TranscriptCoverage::Complete
    );
}

#[test]
fn a_recorded_conversation_lists_the_worktree_it_edited_and_the_pull_request_it_opened() {
    use crate::chat::{
        ChangeKind, CommandAction, FileChange, Item, ItemContent, Role, ToolStatus, runtime::Unread,
    };
    let item = |id: &str, content| Item {
        started_at: None,
        id: id.into(),
        role: Role::Assistant,
        content,
        at: None,
    };
    let unread = Unread {
        restarted: true,
        items: vec![
            item(
                "edit",
                ItemContent::Changes {
                    changes: vec![FileChange {
                        path: "/w/app/.worktrees/feat/src/lib.rs".into(),
                        kind: ChangeKind::Updated,
                        diff: String::new(),
                        lines: crate::chat::LineOrigin::File,
                        patch_too_large: false,
                    }],
                    status: ToolStatus::Succeeded,
                },
            ),
            item(
                "create",
                ItemContent::Command {
                    label: String::new(),
                    command: "gh pr create --fill".into(),
                    working_directory: "/w/app/.worktrees/feat".into(),
                    action: CommandAction::Run,
                    status: ToolStatus::Succeeded,
                    exit_code: Some(0),
                    duration_ms: None,
                    output: "https://github.com/me/repo/pull/1\n".into(),
                },
            ),
        ],
        ..Unread::default()
    };
    let mut items = Items::default();
    let mut found = Vec::new();
    items.read(unread, false, &mut found);
    let facts = facts("/w/app");
    let mut watched = Watched::new();
    watched.source = Source::Recorded;
    watched.apply(
        Scanned {
            found,
            coverage: items.coverage(),
            caught_up: items.settled(),
        },
        Some(&facts),
        &Places::default(),
    );
    let list = assemble(
        &watched,
        Some(&facts),
        &BTreeMap::new(),
        &BTreeMap::new(),
        None,
        &BTreeMap::new(),
        &bases::Heads::default(),
    );
    assert_eq!(list.transcript, TranscriptCoverage::Complete);
    assert_eq!(rows(&list), vec![(1, Relation::Created, false, false)]);
    assert_eq!(
        list.worktrees
            .iter()
            .map(|worktree| (worktree.path.to_str().unwrap(), worktree.pull_request))
            .collect::<Vec<_>>(),
        vec![("/w/app/.worktrees/feat", Some(1))]
    );
}

/// Hosts an Antigravity chat whose record holds `items`, the way the daemon
/// installs one, and tells the Work tracker.
fn host_recorded_chat(host: &SharedHost, items: Vec<crate::chat::Item>) -> TerminalId {
    let recipe = crate::model::LaunchRecipe {
        program: "unused-history-reader".into(),
        arguments: Vec::new(),
        working_directory: std::env::temp_dir(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    host_chat(host, Provider::Antigravity, recipe, None, items)
}

/// Hosts a `provider` chat launched from `recipe`, whose record holds
/// `items`, and tells the Work tracker.
fn host_chat(
    host: &SharedHost,
    provider: Provider,
    recipe: crate::model::LaunchRecipe,
    session_id: Option<String>,
    items: Vec<crate::chat::Item>,
) -> TerminalId {
    use crate::chat::{
        self, Command, Event, Item, ItemContent, Phase, Role,
        protocol::{Adapter, ProcessSpec, Step, TransportSpec},
    };
    struct Idle;
    impl Adapter for Idle {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            let Command::SetModel { model: text, .. } = command else {
                return Ok(Step::default());
            };
            Ok(Step {
                events: vec![Event::Item(Item {
                    id: "extra".into(),
                    role: Role::Assistant,
                    content: ItemContent::Text {
                        text,
                        thinking: false,
                        phase: Phase::Final,
                    },
                    started_at: None,
                    at: None,
                })],
                ..Step::default()
            })
        }
        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let spec = ProcessSpec {
        transport: TransportSpec::History,
        followed: true,
        ..ProcessSpec::from(&recipe)
    };
    let mut initial = Step {
        events: items.into_iter().map(Event::Item).collect(),
        ..Step::default()
    };
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let id = TerminalId::new();
    let execution_instance = uuid::Uuid::new_v4();
    let owner = Arc::downgrade(host);
    let handle =
        chat::runtime::Handle::start(spec, Box::new(Idle), initial, store, None, move |update| {
            crate::host::chat::changed_owned(&owner, id, execution_instance, update);
        })
        .unwrap();
    let mut state = host.lock().unwrap();
    let session = chat::Session {
        id,
        launch: chat::Launch {
            provider,
            recipe,
            session_id,
            draft_model: None,
        },
        proof: Some(state.proof().clone()),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    state.chats.insert(id, {
        let __exec_instance = execution_instance;
        let __session = session;
        let __handle = handle;
        let __stream = crate::host::chat::presentation::ChatStream::shared(
            __handle.clone(),
            __exec_instance,
            &__session,
            BTreeMap::new(),
            BTreeMap::new(),
        );
        crate::host::chat::Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: false,
            stream: __stream,
        }
    });
    state.chat_added(id);
    id
}

#[test]
fn a_watch_arriving_after_a_pass_takes_its_watches_preserves_lookups() {
    let host = crate::host::service::test_host();
    let work = Handle::idle(Arc::downgrade(&host));
    let directory = tempfile::tempdir().unwrap();
    let conversation = host_chat(
        &host,
        Provider::Antigravity,
        crate::model::LaunchRecipe {
            program: "unused-history-reader".into(),
            arguments: Vec::new(),
            working_directory: directory.path().to_owned(),
            environment: Default::default(),
            unset_environment: Default::default(),
        },
        None,
        Vec::new(),
    );
    let key = key("me", 8);
    {
        let mut state = work.conversations();
        state.watched.insert(
            conversation,
            watched(&[(
                Reference::PullRequest(key.clone()),
                Relation::Mentioned,
                false,
            )]),
        );
        state.observed.insert(
            key.clone(),
            observed_now(&listed(key.number, "feature", "OPEN"), 1, None),
        );
        assert!(state.watched[&conversation].watchers.is_empty());
    }

    // The pass captured no watches before I/O. Reconciliation must use
    // the facts installed by the watch that arrived while it was out.
    let delivery = Arc::new(DeliveryQueue::new(1, 16));
    work.watch_conversation(&host, 1, conversation, Arc::downgrade(&delivery))
        .unwrap();
    let mut state = work.conversations();
    state.prune_caches();
    assert!(state.observed.contains_key(&key));
}

#[test]
fn a_joining_watch_publishes_its_changed_list_to_earlier_watchers() {
    let host = crate::host::service::test_host();
    let work = Handle::idle(Arc::downgrade(&host));
    let conversation = host_recorded_chat(&host, Vec::new());
    let first = Arc::new(DeliveryQueue::new(1, 16));
    let second = Arc::new(DeliveryQueue::new(2, 16));
    let (prior, list) = work
        .watch_conversation(&host, 1, conversation, Arc::downgrade(&first))
        .unwrap();
    assert!(list.pull_requests.is_empty());

    let found = transcript::Found {
        signal: Signal {
            reference: Reference::PullRequest(key("me", 8)),
            relation: Relation::Mentioned,
            directory: None,
        },
        by_subagent: false,
        origin: Default::default(),
    };
    work.conversations()
        .watched
        .get_mut(&conversation)
        .unwrap()
        .record(found);
    let (current, list) = work
        .watch_conversation(&host, 2, conversation, Arc::downgrade(&second))
        .unwrap();
    assert!(current > prior);
    assert_eq!(first.queued(), 1);
    assert_eq!(second.queued(), 0);
    let ServerMessage::ConversationPullRequests {
        conversation: published,
        revision,
        pull_requests,
    } = first.pop().unwrap().into_message()
    else {
        panic!("expected the conversation's pull requests");
    };
    assert_eq!(published, conversation);
    assert_eq!(revision, current);
    assert_eq!(*pull_requests, list);
}

#[test]
fn a_pull_request_the_person_merged_says_so_before_github_is_asked_again() {
    let work = Handle::idle(std::sync::Weak::new());
    let snapshot = facts("/w/app").project.unwrap().snapshot.unwrap();
    {
        let mut shared = work.shared();
        shared.track(Path::new("/w/app"), "app", 0, None).snapshot = Some(snapshot.clone());
        let mut other = (*snapshot).clone();
        other.repository = repo("someone-else");
        shared
            .track(Path::new("/w/other"), "other", 1, None)
            .snapshot = Some(Arc::new(other));
    }
    let merged = key(&snapshot.repository.owner, 7);
    work.conversations().observed.insert(
        merged.clone(),
        observed_now(&listed(7, "feature", "OPEN"), 1, None),
    );

    work.pull_request_merged(&(&merged).into(), &listed(7, "feature", "MERGED"), None);

    assert_eq!(
        work.conversations().observed[&merged]
            .pull_request
            .as_ref()
            .unwrap()
            .state,
        PullRequestState::Merged
    );
    let asks = |project: &str| {
        let shared = work.shared();
        let tracked = &shared.projects[Path::new(project)];
        (tracked.poll_requested, tracked.fresh_requested)
    };
    assert_eq!(asks("/w/app"), (true, true));
    assert_eq!(asks("/w/other"), (false, false));
}

#[test]
fn unchanged_forge_polls_stamp_activity_only_after_an_hour() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("work.sqlite3");
    let store = super::super::store::Store::open(&database).unwrap();
    let work = Handle::load(std::sync::Weak::new(), Some(store), 7);
    let snapshot = facts("/w/app").project.unwrap().snapshot.unwrap();
    let audit = rusqlite::Connection::open(&database).unwrap();
    audit
        .execute_batch(
            "CREATE TABLE activity_updates (recorded INTEGER);
             CREATE TRIGGER count_activity AFTER UPDATE OF last_used_at_unix_ms ON forge
             BEGIN INSERT INTO activity_updates VALUES (1); END;",
        )
        .unwrap();
    for number in 0..14 {
        let repository = directory.path().join(format!("repo-{number}"));
        work.shared().track(&repository, "repo", 0, None).local = Some(Arc::default());
    }
    let mut tickets = super::super::tickets::Memory::default();
    let mut poll_wave = || {
        for tracked in work.shared().projects.values_mut() {
            tracked.poll_requested = true;
        }
        let mut polls = 0;
        work.forge_tick(&mut tickets, |_, _, _, _| {
            polls += 1;
            forge::Outcome::Synced((*snapshot).clone())
        });
        assert_eq!(polls, 14);
    };
    poll_wave();
    for _ in 0..2 {
        // Unchanged polls observed in distinct wall-clock milliseconds.
        std::thread::sleep(Duration::from_millis(2));
        poll_wave();
    }
    let updates: u32 = audit
        .query_row("SELECT count(*) FROM activity_updates", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(updates, 0);
    let repository = directory.path().join("repo-0");
    let previous = work
        .store(|store| store.forge_snapshot(&repository))
        .unwrap();
    work.shared()
        .projects
        .get_mut(&repository)
        .unwrap()
        .last_forge_activity_write = Some(Instant::now() - super::super::FORGE_ACTIVITY_STAMP);
    poll_wave();
    assert_eq!(
        audit
            .query_row("SELECT count(*) FROM activity_updates", [], |row| row
                .get::<_, u32>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        work.store(|store| store.forge_snapshot(&repository))
            .unwrap(),
        previous
    );
}

#[test]
fn a_listing_is_written_down_at_once_for_what_the_next_daemon_acts_on() {
    let directory = tempfile::tempdir().unwrap();
    let repository = directory.path().join("repo");
    let database = directory.path().join("work.sqlite3");
    let store = super::super::store::Store::open(&database).unwrap();
    let work = Handle::load(std::sync::Weak::new(), Some(store), 7);
    work.shared().track(&repository, "repo", 0, None).local = Some(Arc::default());
    let empty = forge::Snapshot {
        pull_requests: Vec::new(),
        ..(*facts("/w/app").project.unwrap().snapshot.unwrap()).clone()
    };
    let listing = |title: &str, state: &str| {
        let mut only = listed(1, "feat", state);
        only.title = title.into();
        forge::Snapshot {
            pull_requests: vec![only],
            ..empty.clone()
        }
    };
    let mut tickets = super::super::tickets::Memory::default();
    let mut poll = |snapshot: &forge::Snapshot| {
        work.shared()
            .projects
            .get_mut(&repository)
            .unwrap()
            .poll_requested = true;
        work.forge_tick(&mut tickets, |_, _, _, _| {
            forge::Outcome::Synced(snapshot.clone())
        });
    };
    let written = || {
        let (_, json) = work
            .store(|store| store.forge_snapshot(&repository))
            .unwrap()
            .unwrap();
        serde_json::from_str::<forge::Snapshot>(&json)
            .unwrap()
            .pull_requests
            .pop()
            .map(|listed| listed.title)
    };
    let titled = |title: &str| Some(title.to_owned());

    poll(&listing("first", "OPEN"));
    assert_eq!(written(), titled("first"));
    poll(&listing("second", "OPEN"));
    assert_eq!(written(), titled("first"), "it was only just written down");
    work.keep_listings();
    assert_eq!(
        written(),
        titled("second"),
        "a daemon that stops leaves the last one"
    );

    poll(&listing("third", "OPEN"));
    assert_eq!(written(), titled("second"));
    work.shared()
        .projects
        .get_mut(&repository)
        .unwrap()
        .last_forge_snapshot_write = Some(Instant::now() - super::super::LISTING_STAMP);
    // This poll finds nothing new, but the one before did.
    poll(&listing("third", "OPEN"));
    assert_eq!(written(), titled("third"));

    poll(&listing("merged", "MERGED"));
    assert_eq!(written(), titled("merged"));
    poll(&empty);
    assert_eq!(written(), None);

    // What could not be written down is due at the next poll.
    let other = rusqlite::Connection::open(&database).unwrap();
    other
        .execute_batch(
            "CREATE TRIGGER refuse BEFORE UPDATE ON forge
             BEGIN SELECT RAISE(ABORT, 'no room'); END;",
        )
        .unwrap();
    poll(&listing("opened", "OPEN"));
    assert_eq!(written(), None);
    other.execute_batch("DROP TRIGGER refuse;").unwrap();
    poll(&listing("opened", "OPEN"));
    assert_eq!(written(), titled("opened"));
}

/// The person may have moved the card of a pull request that GitHub listed
/// just before an update or a crash ended the daemon.
#[test]
fn an_earlier_daemons_listing_ends_no_pin() {
    let directory = tempfile::tempdir().unwrap();
    let repository = directory.path().join("repo");
    let mut store =
        super::super::store::Store::open(&directory.path().join("work.sqlite3")).unwrap();
    let column = crate::work::Column::InReview;
    store
        .set_pin(&repository, "branch:new", Some(column))
        .unwrap();
    let work = Handle::load(std::sync::Weak::new(), Some(store), 7);
    let listing = facts("/w/app").project.unwrap().snapshot.unwrap();
    let restored = super::super::Restored {
        forge: Some((1, (*listing).clone())),
        ..Default::default()
    };
    let id = work
        .shared()
        .track(&repository, "repo", 0, Some(restored))
        .id;
    let scan = |sequence| {
        let job = super::super::Job {
            repository: repository.clone(),
            id,
            first: sequence == 1,
            previous: None,
            change: Default::default(),
            full: true,
            in_use: Arc::default(),
            hints: Arc::default(),
            sequence,
        };
        work.publish(job, Ok(Default::default()));
    };
    let pinned = || {
        let kept = work.store(|store| store.pins()).unwrap().len();
        assert_eq!(work.shared().pins.len(), kept);
        kept
    };

    scan(1);
    assert_eq!(pinned(), 1);
    let mut tickets = super::super::tickets::Memory::default();
    work.forge_tick(&mut tickets, |_, _, _, _| {
        forge::Outcome::Synced((*listing).clone())
    });
    scan(2);
    assert_eq!(pinned(), 0, "now GitHub has no such pull request");
}

#[test]
fn a_changed_poll_publishes_while_the_store_is_busy_and_rechecks_the_checkout() {
    let directory = tempfile::tempdir().unwrap();
    let repository = directory.path().join("repo");
    let mut store =
        super::super::store::Store::open(&directory.path().join("work.sqlite3")).unwrap();
    let snapshot = facts("/w/app").project.unwrap().snapshot.unwrap();
    let json = serde_json::to_string(snapshot.as_ref()).unwrap();
    store.save_forge_snapshot(&repository, 1, &json).unwrap();
    let work = Handle::load(std::sync::Weak::new(), Some(store), 7);
    let restored = || super::super::Restored {
        forge: Some((1, (*snapshot).clone())),
        ..Default::default()
    };
    work.shared()
        .track(&repository, "repo", 0, Some(restored()))
        .local = Some(Arc::default());
    let mut changed = (*snapshot).clone();
    changed.pull_requests.clear();
    let result = std::thread::scope(|scope| {
        let store = work.0.store.lock().unwrap();
        scope.spawn(|| {
            work.forge_tick(
                &mut super::super::tickets::Memory::default(),
                |_, _, _, _| forge::Outcome::Synced(changed.clone()),
            );
        });
        let (reopened, done) = std::sync::mpsc::channel();
        let work = &work;
        let repository = &repository;
        scope.spawn(move || {
            let (mut shared, timeout) = work
                .0
                .updated
                .wait_timeout_while(work.shared(), Duration::from_secs(5), |shared| {
                    shared.projects[repository].polls == 0
                })
                .unwrap();
            assert!(!timeout.timed_out(), "poll facts were not published");
            assert!(
                shared.projects[repository]
                    .snapshot
                    .as_ref()
                    .unwrap()
                    .pull_requests
                    .is_empty()
            );
            shared.track(repository, "repo", 1, Some(restored()));
            reopened.send(()).unwrap();
        });
        let result = done.recv_timeout(Duration::from_secs(5));
        drop(store);
        result
    });
    assert_eq!(result, Ok(()), "the store held up a board reader");
    assert_eq!(
        work.store(|store| store.forge_snapshot(&repository))
            .unwrap(),
        Some((1, json))
    );
}

#[test]
fn a_poll_from_before_a_close_does_not_overwrite_a_reopened_checkout() {
    use crate::{host::model::Registry, workspace_model::ModelEdit};

    let directory = tempfile::tempdir().unwrap();
    let repository = directory.path().join("repo");
    let registry = Arc::new(crate::host::model::RegistryMutex::new(
        "registry",
        Registry::at(&directory.path().join("registry.sqlite3")).unwrap(),
    ));
    let kind = crate::model::ProjectKind::Git;
    assert!(
        registry
            .lock()
            .unwrap()
            .apply(&ModelEdit::OpenProject {
                repository: repository.clone(),
                name: "repo".into(),
                kind,
            })
            .unwrap()
            .changed
    );
    let host = crate::host::service::test_host();
    host.services()
        .set_execution_registry(Some(registry.clone()));
    let mut store =
        super::super::store::Store::open(&directory.path().join("work.sqlite3")).unwrap();
    let snapshot = facts("/w/app").project.unwrap().snapshot.unwrap();
    let json = serde_json::to_string(snapshot.as_ref()).unwrap();
    store.save_forge_snapshot(&repository, 1, &json).unwrap();
    let work = Handle::load(Arc::downgrade(&host), Some(store), 7);
    let scanner = super::super::Scanner::default();
    assert!(scanner.refresh_projects(&work, &host));
    let id = {
        let mut shared = work.shared();
        let tracked = shared.projects.get_mut(&repository).unwrap();
        tracked.local = Some(Arc::default());
        tracked.id
    };
    work.forge_tick(
        &mut super::super::tickets::Memory::default(),
        |target, _, _, _| {
            assert_eq!(target.repository, repository);
            {
                let mut registry = registry.lock().unwrap();
                registry
                    .apply(&ModelEdit::CloseProject {
                        repository: repository.clone(),
                    })
                    .unwrap();
                assert!(
                    registry
                        .apply(&ModelEdit::ReopenProject {
                            repository: repository.clone(),
                            name: "repo".into(),
                            kind,
                        })
                        .unwrap()
                        .changed
                );
            }
            work.projects_changed();
            assert!(scanner.refresh_projects(&work, &host));
            let mut changed = (*snapshot).clone();
            changed.pull_requests.clear();
            forge::Outcome::Synced(changed)
        },
    );

    {
        let shared = work.shared();
        let reopened = &shared.projects[&repository];
        assert_ne!(reopened.id, id);
        assert_eq!(reopened.snapshot.as_deref(), Some(snapshot.as_ref()));
    }
    assert_eq!(
        work.store(|store| store.forge_snapshot(&repository))
            .unwrap(),
        Some((1, json))
    );
}

/// Makes `folder` with an empty repository in its `.git`.
fn create_repository(folder: &Path) {
    let git = folder.join(".git");
    for directory in ["objects", "refs"] {
        std::fs::create_dir_all(git.join(directory)).unwrap();
    }
    std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
}

/// A folder without its `.git` may be the empty mount point of a disk that is
/// not there yet, so only closing the project forgets what is known of it.
#[test]
fn a_project_whose_git_directory_is_gone_for_a_while_keeps_what_is_known_of_it() {
    use crate::{
        host::{
            model::Registry,
            service::test_host,
            work::{Job, Scanner, store},
        },
        model::ProjectKind,
        repository::CancellationToken,
        work::Scope,
        workspace_model::ModelEdit,
    };

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    // The project lies inside another repository, which is not its own.
    create_repository(&root);
    let folder = root.join("notes");
    create_repository(&folder);
    let (git, away) = (folder.join(".git"), root.join("away"));
    let registry = Arc::new(crate::host::model::RegistryMutex::new(
        "registry",
        Registry::at(&root.join("registry.sqlite3")).unwrap(),
    ));
    registry
        .lock()
        .unwrap()
        .apply(&ModelEdit::OpenProject {
            repository: folder.clone(),
            name: "Notes".into(),
            kind: ProjectKind::Git,
        })
        .unwrap();
    let database = root.join("work.sqlite3");
    let snapshot = facts("/w/app").project.unwrap().snapshot.unwrap();
    let mut store = store::Store::open(&database).unwrap();
    store
        .save_forge_snapshot(
            &folder,
            1,
            &serde_json::to_string(snapshot.as_ref()).unwrap(),
        )
        .unwrap();
    let host = test_host();
    host.services()
        .set_execution_registry(Some(registry.clone()));
    let work = Handle::load(Arc::downgrade(&host), Some(store), 7);
    let scanner = Scanner::default();
    let scanned = |result| {
        let id = work.shared().projects[&folder].id;
        let job = Job {
            repository: folder.clone(),
            id,
            first: true,
            previous: None,
            change: Default::default(),
            full: true,
            in_use: Arc::default(),
            hints: Arc::default(),
            sequence: 1,
        };
        work.publish(job, result);
    };
    let projection = || work.0.conversations.projection.load(Ordering::Acquire);
    let shown = || work.resolve(&host, &Scope::All).unwrap().len();

    assert!(scanner.refresh_projects(&work, &host));
    let id = work.shared().projects[&folder].id;
    scanned(Ok(Default::default()));
    assert_eq!(shown(), 1);

    std::fs::rename(&git, &away).unwrap();
    assert!(scanner.refresh_projects(&work, &host));
    scanned(Err("no repository".into()));
    assert_eq!(shown(), 0);
    {
        let shared = work.shared();
        let tracked = &shared.projects[&folder];
        assert_eq!(tracked.id, id);
        assert!(tracked.local.is_some());
        assert_eq!(tracked.snapshot.as_deref(), Some(snapshot.as_ref()));
    }
    // Its notices about merged worktrees stand until it can be read again.
    let merged = work.merged_worktree_scan();
    assert!(merged.open_projects.contains(&folder));
    assert!(merged.scanned_projects.is_empty());
    let target = forge::Target {
        repository: folder.clone(),
        root: None,
        checked_out: Vec::new(),
    };
    assert!(matches!(
        forge::poll(
            &target,
            &mut forge::Memory::default(),
            forge::Freshness::Unwatched,
            &CancellationToken::new(),
        ),
        forge::Outcome::Failed(_)
    ));

    // A daemon that starts meanwhile knows the project too.
    let restarted = Handle::load(
        Arc::downgrade(&host),
        Some(store::Store::open(&database).unwrap()),
        7,
    );
    assert!(Scanner::default().refresh_projects(&restarted, &host));
    assert_eq!(
        restarted.shared().projects[&folder].snapshot.as_deref(),
        Some(snapshot.as_ref())
    );

    // Its return is news to conversations even if nothing in it moved.
    std::fs::rename(&away, &git).unwrap();
    let before = projection();
    scanned(Ok(Default::default()));
    assert_ne!(projection(), before);
    assert_eq!(shown(), 1);
    assert!(
        work.merged_worktree_scan()
            .scanned_projects
            .contains(&folder)
    );
    assert_eq!(work.shared().projects[&folder].id, id);
    let before = projection();
    scanned(Ok(Default::default()));
    assert_eq!(projection(), before);

    registry
        .lock()
        .unwrap()
        .apply(&ModelEdit::CloseProject {
            repository: folder.clone(),
        })
        .unwrap();
    assert!(scanner.refresh_projects(&work, &host));
    assert!(work.shared().projects.is_empty());
}

#[test]
fn closing_projects_and_watches_releases_branch_history_but_keeps_reads_before_restart() {
    use crate::{
        host::{
            model::Registry,
            service::test_host,
            work::{Scanner, store, tickets},
        },
        model::{LaunchRecipe, ProjectKind},
        workspace_model::ModelEdit,
    };

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let closing = root.join("closing");
    let remaining = root.join("remaining");
    let database = root.join("work.sqlite3");
    let registry = Arc::new(crate::host::model::RegistryMutex::new(
        "registry",
        Registry::at(&root.join("registry.sqlite3")).unwrap(),
    ));
    for repository in [&closing, &remaining] {
        create_repository(repository);
        registry
            .lock()
            .unwrap()
            .apply(&ModelEdit::OpenProject {
                repository: repository.clone(),
                name: repository.file_name().unwrap().to_str().unwrap().into(),
                kind: ProjectKind::Git,
            })
            .unwrap();
    }

    let snapshot = facts("/w/app").project.unwrap().snapshot.unwrap();
    let json = serde_json::to_string(snapshot.as_ref()).unwrap();
    let mut persisted = store::Store::open(&database).unwrap();
    persisted.save_forge_snapshot(&remaining, 1, &json).unwrap();
    persisted.save_forge_snapshot(&closing, 2, &json).unwrap();
    for ordinal in 0..store::INACTIVE_FORGE_SNAPSHOTS {
        // Legacy inactive payloads need never be decoded during restoration.
        persisted
            .save_forge_snapshot(
                &root.join(format!("history-{ordinal}")),
                u64::try_from(ordinal).unwrap() + 3,
                "old snapshot format",
            )
            .unwrap();
    }

    let host = test_host();
    host.services()
        .set_execution_registry(Some(registry.clone()));
    let work = Handle::load(Arc::downgrade(&host), Some(persisted), 7);
    let scanner = Scanner::default();
    assert!(scanner.refresh_projects(&work, &host));
    let closing_snapshot =
        Arc::downgrade(work.shared().projects[&closing].snapshot.as_ref().unwrap());

    let watch = |client, repository: &Path| {
        let id = host_chat(
            &host,
            Provider::Antigravity,
            LaunchRecipe {
                program: "unused-history-reader".into(),
                arguments: Vec::new(),
                working_directory: repository.to_owned(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            None,
            Vec::new(),
        );
        let delivery = Arc::new(DeliveryQueue::new(client, 16));
        work.watch_conversation(&host, client, id, Arc::downgrade(&delivery))
            .unwrap();
        (id, delivery)
    };
    let (closing_chat, closing_delivery) = watch(1, &closing);
    let (remaining_chat, _remaining_delivery) = watch(2, &remaining);
    let mut files = files::Watches::new(|| {});
    work.conversation_pass(&host, &mut files);

    let shared_branch = (RepoKeyOrd::from(&repo("me")), "shared".to_owned());
    let closing_branch = (RepoKeyOrd::from(&repo("me")), "closing".to_owned());
    let closing_pr = key("me", 8);
    let shared_pr = key("me", 9);
    {
        let mut state = work.conversations();
        state.branches.extend([
            (
                shared_branch.clone(),
                BranchLookup {
                    number: Some(9),
                    checked: Instant::now(),
                    failures: 0,
                },
            ),
            (
                closing_branch.clone(),
                BranchLookup {
                    number: None,
                    checked: Instant::now(),
                    failures: 0,
                },
            ),
        ]);
        for (key, branch) in [(&closing_pr, "closing"), (&shared_pr, "shared")] {
            state.observed.insert(
                key.clone(),
                observed_now(&listed(key.number, branch, "OPEN"), 3, None),
            );
        }
        for (id, references) in [
            (
                closing_chat,
                vec![
                    branch(None, "shared"),
                    branch(None, "closing"),
                    Reference::PullRequest(closing_pr.clone()),
                ],
            ),
            (remaining_chat, vec![branch(None, "shared")]),
        ] {
            let watched = state.watched.get_mut(&id).unwrap();
            for reference in references {
                watched.record(transcript::Found {
                    signal: Signal {
                        reference,
                        relation: Relation::Mentioned,
                        directory: None,
                    },
                    by_subagent: false,
                    origin: Default::default(),
                });
            }
        }
    }
    work.conversation_pass(&host, &mut files);
    assert_eq!(work.conversations().branches.len(), 2);
    assert_eq!(work.conversations().observed.len(), 2);

    let switch = |conversation| {
        work.watch_conversation(&host, 1, conversation, Arc::downgrade(&closing_delivery))
            .unwrap()
            .1
    };
    switch(remaining_chat);
    work.conversation_pass(&host, &mut files);
    let reopened = switch(closing_chat);
    for number in [8, 9] {
        let row = reopened
            .pull_requests
            .iter()
            .find(|row| row.number == number)
            .unwrap();
        assert_eq!(
            row.pull_request.as_ref().unwrap().state,
            PullRequestState::Open
        );
    }
    {
        let state = work.conversations();
        let (_, facts) = state.watched[&closing_chat].facts.as_ref().unwrap();
        let (lookups, _) = state.due_lookups(
            &[closing_chat],
            &BTreeMap::from([(closing_chat, facts.clone())]),
        );
        assert!(lookups.is_empty());
    }

    // Deliver a successful poll after its checkout has closed and the
    // scanner has pruned the oldest inactive row. Keeping a recently closed
    // checkout warm must preserve the snapshot from before it closed.
    work.shared().projects.get_mut(&closing).unwrap().local = Some(Arc::default());
    work.forge_tick(&mut tickets::Memory::default(), |target, _, _, _| {
        assert_eq!(target.repository, closing);
        registry
            .lock()
            .unwrap()
            .apply(&ModelEdit::CloseProject {
                repository: closing.clone(),
            })
            .unwrap();
        assert!(scanner.refresh_projects(&work, &host));
        work.unwatch_conversation(1);
        let mut changed = (*snapshot).clone();
        changed.pull_requests.clear();
        forge::Outcome::Synced(changed)
    });
    work.conversation_pass(&host, &mut files);

    {
        let mut state = work.conversations();
        assert!(state.watched[&closing_chat].facts.is_some());
        assert!(state.watched[&closing_chat].sent.is_none());
        state
            .watched
            .get_mut(&closing_chat)
            .unwrap()
            .unwatched_since = Some(Instant::now() - KEPT_UNWATCHED);
    }
    work.conversation_pass(&host, &mut files);
    {
        let state = work.conversations();
        assert!(state.watched[&closing_chat].facts.is_none());
        assert!(state.watched[&closing_chat].sent.is_none());
        assert!(
            state.watched[&closing_chat]
                .references
                .contains_key(&Reference::PullRequest(closing_pr.clone()))
        );
        // A read no watch names is kept, so the chat lists it at once when
        // it is watched again; the branch, which says nothing by itself,
        // goes.
        assert_eq!(
            state.observed.keys().collect::<BTreeSet<_>>(),
            BTreeSet::from([&closing_pr, &shared_pr])
        );
        assert_eq!(state.branches.keys().collect::<Vec<_>>(), [&shared_branch]);
    }
    assert!(closing_snapshot.upgrade().is_none());
    assert_eq!(
        work.store(|store| store.forge_snapshot(&closing)).unwrap(),
        Some((2, json))
    );
    work.unwatch_conversation(2);
    work.conversation_pass(&host, &mut files);
    work.conversations()
        .watched
        .get_mut(&remaining_chat)
        .unwrap()
        .unwatched_since = Some(Instant::now() - KEPT_UNWATCHED);
    work.conversation_pass(&host, &mut files);
    assert_eq!(work.conversations().observed.len(), 2);
    assert!(work.conversations().branches.is_empty());
    drop(work);

    let restarted = Handle::load(
        Arc::downgrade(&host),
        Some(store::Store::open(&database).unwrap()),
        7,
    );
    assert!(Scanner::default().refresh_projects(&restarted, &host));
    let shared = restarted.shared();
    assert_eq!(shared.projects.keys().collect::<Vec<_>>(), [&remaining]);
    let tracked = &shared.projects[&remaining];
    assert_eq!(tracked.snapshot.as_deref(), Some(snapshot.as_ref()));
    assert!(matches!(
        tracked.forge,
        crate::work::Forge::Synced { at_unix_ms: 1, .. }
    ));
    drop(shared);
    assert!(
        restarted
            .store(|store| store.forge_snapshot(&root.join("history-0")))
            .unwrap()
            .is_none()
    );
}

#[test]
fn conversation_watch_can_retry_a_reserved_chat_until_it_is_hosted() {
    use crate::{
        model::{HostIncarnation, HostSessionId, HostSessionProof},
        terminal_ipc::{ClientRequest, ServerResponse},
    };
    let host: SharedHost = Arc::new(crate::host::state::HostLock::new(
        crate::host::state::HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new(uuid::Uuid::new_v4().to_string()),
            host_incarnation: HostIncarnation::new(uuid::Uuid::new_v4().to_string()),
            boot_id: crate::daemon::read_boot_id().unwrap(),
        }),
    ));
    let work = Handle::idle(Arc::downgrade(&host));
    let id = host_recorded_chat(&host, Vec::new());
    // Keep the fixture's record off the host until the start settles.
    let record = {
        let mut state = host.lock().unwrap();
        state.services.set_work(Some(work.clone()));
        state.register_client(1);
        let record = state.chats.remove(&id).unwrap();
        state.chat_spawning.insert(id, record.session());
        record
    };
    let watch = |conversation| {
        crate::host::client::process_request(
            &host,
            1,
            ClientRequest::WatchConversationPullRequests { conversation },
        )
    };

    let pending = watch(id).unwrap_err();
    assert_eq!(pending.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(pending.retryable);
    let unknown = watch(TerminalId::new()).unwrap_err();
    assert_eq!(unknown.code, ProtocolErrorCode::InvalidRequest);
    assert!(!unknown.retryable);
    assert!(work.conversations().watched.is_empty());

    assert!(
        host.lock()
            .unwrap()
            .clear_chat_reservation(&record.session())
    );
    assert!(!watch(id).unwrap_err().retryable);
    {
        let mut state = host.lock().unwrap();
        state.chats.insert(id, record);
        state.chat_added(id);
    }
    assert!(matches!(
        watch(id).unwrap().0,
        ServerResponse::Work(crate::work::Response::WatchingConversation { .. })
    ));
    assert!(work.conversations().watched[&id].watchers.contains_key(&1));

    let record = host.lock().unwrap().chats.remove(&id).unwrap();
    let _ = record.handle().close();
}

#[test]
fn a_recorded_chat_added_while_the_loop_waits_is_read_without_anything_showing_it() {
    use crate::chat::{CommandAction, Item, ItemContent, Role, ToolStatus};
    use crate::model::{HostIncarnation, HostSessionId, HostSessionProof};
    let host: SharedHost = Arc::new(crate::host::state::HostLock::new(
        crate::host::state::HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new(uuid::Uuid::new_v4().to_string()),
            host_incarnation: HostIncarnation::new(uuid::Uuid::new_v4().to_string()),
            boot_id: crate::daemon::read_boot_id().unwrap(),
        }),
    ));
    let work = Handle::idle(Arc::downgrade(&host));
    host.services().set_work(Some(work.clone()));
    let signal = &work.0.conversations.signal;

    let mut files = files::Watches::new(|| {});
    // Nothing to read: the loop would wait for input.
    let observed = signal.observe().unwrap();
    assert_eq!(
        work.conversation_pass(&host, &mut files),
        NextPass::default()
    );

    let id = host_recorded_chat(
        &host,
        vec![Item {
            id: "create".into(),
            role: Role::Assistant,
            content: ItemContent::Command {
                label: String::new(),
                command: "gh pr create --fill".into(),
                working_directory: "/w/app".into(),
                action: CommandAction::Run,
                status: ToolStatus::Succeeded,
                exit_code: Some(0),
                duration_ms: None,
                output: "https://github.com/me/repo/pull/1\n".into(),
            },
            started_at: None,
            at: None,
        }],
    );
    // The loop's wait ends: it was told.
    signal.wait(observed, Duration::from_secs(5));
    assert_ne!(signal.observe(), Some(observed));

    // Followed with no watcher, and read from its start.
    assert_eq!(
        work.conversation_pass(&host, &mut files),
        NextPass::default()
    );
    {
        let mut state = work.conversations();
        let watched = state.watched.get_mut(&id).unwrap();
        assert!(watched.watchers.is_empty());
        assert_eq!(numbers(watched), [1]);
        assert_eq!(watched.coverage, TranscriptCoverage::Complete);
        watched.input.read = Some(Instant::now() - TICK);
    }

    // A daemon-origin command writes a record without provider output or
    // visible presentation. The next record read is triggered by that write.
    let observed = signal.observe().unwrap();
    let handle = host.lock().unwrap().chats[&id].handle();
    handle
        .command(crate::chat::Command::SetModel {
            model: "https://github.com/me/repo/pull/2".into(),
            reasoning: None,
        })
        .unwrap();
    assert_ne!(signal.observe(), Some(observed));
    assert_eq!(
        work.conversation_pass(&host, &mut files),
        NextPass::default()
    );
    assert_eq!(numbers(&work.conversations().watched[&id]), [1, 2]);

    let record = host.lock().unwrap().chats.remove(&id).unwrap();
    let _ = record.handle().close();
}

#[test]
fn an_inspected_claude_chat_finds_its_first_transcript_when_a_turn_starts() {
    use crate::model::{HostIncarnation, HostSessionId, HostSessionProof};
    let host: SharedHost = Arc::new(crate::host::state::HostLock::new(
        crate::host::state::HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new(uuid::Uuid::new_v4().to_string()),
            host_incarnation: HostIncarnation::new(uuid::Uuid::new_v4().to_string()),
            boot_id: crate::daemon::read_boot_id().unwrap(),
        }),
    ));
    let work = Handle::idle(Arc::downgrade(&host));
    host.services().set_work(Some(work.clone()));
    let signal = &work.0.conversations.signal;
    let home = tempfile::Builder::new()
        .prefix("cagents-conversations-claude-")
        .tempdir()
        .unwrap();
    let home = home.path().canonicalize().map(|path| (path, home)).unwrap();
    let project = home.0.join("project");
    std::fs::create_dir(&project).unwrap();
    let session = uuid::Uuid::new_v4().to_string();
    let recipe = crate::model::LaunchRecipe {
        program: "claude".into(),
        arguments: Vec::new(),
        working_directory: project.clone(),
        environment: [("HOME".into(), home.0.to_string_lossy().into_owned())].into(),
        unset_environment: Default::default(),
    };
    let id = host_chat(
        &host,
        Provider::Claude,
        recipe,
        Some(session.clone()),
        Vec::new(),
    );
    let queue = Arc::new(crate::host::delivery::DeliveryQueue::new(1, 16));
    work.watch_conversation(&host, 1, id, Arc::downgrade(&queue))
        .unwrap();
    let mut files = files::Watches::new(|| {});

    // Opened before its first prompt: Claude has written no transcript.
    // The inspector has been waiting long enough to back off far.
    work.input_changed(id);
    work.conversation_pass(&host, &mut files);
    let missed = |work: &Handle| {
        let state = work.conversations();
        let watched = &state.watched[&id];
        (watched.source == Source::Pending, watched.searches_missed)
    };
    assert_eq!(missed(&work), (true, 1));
    let waited = |work: &Handle| {
        let mut state = work.conversations();
        let watched = state.watched.get_mut(&id).unwrap();
        watched.input.read = Some(Instant::now() - TICK);
        watched.searches_missed = 5;
        watched.search_after = Some(Instant::now() + Duration::from_secs(120));
    };
    waited(&work);

    // The prompt starts a turn, which is input, before Claude has written
    // the transcript: the search misses again, but backs off from its start.
    let observed = signal.observe().unwrap();
    work.activity_changed(id);
    assert_ne!(signal.observe(), Some(observed));
    work.conversation_pass(&host, &mut files);
    assert_eq!(missed(&work), (true, 1));
    let soon = work.conversations().watched[&id].search_after.unwrap();
    assert!(soon <= Instant::now() + search_backoff(1));

    // Claude writes it, which no watch reports; the short backoff ends.
    let key: String = project
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let directory = home.0.join(".claude/projects").join(key);
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join(format!("{session}.jsonl")), "").unwrap();
    work.conversations()
        .watched
        .get_mut(&id)
        .unwrap()
        .search_after = Some(Instant::now());
    work.conversation_pass(&host, &mut files);
    assert_eq!(missed(&work), (false, 0));

    // Once found, activity is not input: its file watch is.
    let observed = signal.observe().unwrap();
    work.activity_changed(id);
    assert_eq!(signal.observe(), Some(observed));

    let record = host.lock().unwrap().chats.remove(&id).unwrap();
    let _ = record.handle().close();
}

/// A long conversation's newest work is at the end of its transcript. The
/// backlog before it is read without pauses, and the list is published from
/// it without waiting for GitHub, which a thread of its own asks.
#[test]
fn a_backlog_is_read_and_listed_without_waiting_for_github() {
    let host = crate::host::service::test_host();
    let work = Handle::idle(Arc::downgrade(&host));
    let home = tempfile::Builder::new()
        .prefix("cagents-conversations-backlog-")
        .tempdir()
        .unwrap();
    let root = home.path().canonicalize().unwrap();
    let project = root.join("project");
    std::fs::create_dir(&project).unwrap();
    let session = uuid::Uuid::new_v4().to_string();
    let directory = root.join(".claude/projects").join(
        project
            .to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect::<String>(),
    );
    std::fs::create_dir_all(&directory).unwrap();
    let filler = format!(
        "{}\n",
        serde_json::json!({"type": "user", "message": {"content": "x".repeat(1024 * 1024)}})
    );
    let passes = 3;
    let mut transcript = mention(20);
    while (transcript.len() as u64) < (passes - 1) * READ_PER_PASS {
        transcript.push_str(&filler);
    }
    transcript.push_str(&mention(21));
    std::fs::write(directory.join(format!("{session}.jsonl")), transcript).unwrap();
    let id = host_chat(
        &host,
        Provider::Claude,
        crate::model::LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: project,
            environment: [("HOME".into(), root.to_string_lossy().into_owned())].into(),
            unset_environment: Default::default(),
        },
        Some(session),
        Vec::new(),
    );
    let queue = Arc::new(DeliveryQueue::new(1, 16));
    work.watch_conversation(&host, 1, id, Arc::downgrade(&queue))
        .unwrap();
    let conversations = &work.0.conversations;
    let mut files = files::Watches::new(|| {});

    let asked = conversations.lookups.observe();
    for pass in 1..=passes {
        let next = work.conversation_pass(&host, &mut files);
        let read = work.conversations().watched[&id].coverage == TranscriptCoverage::Complete;
        assert_eq!(read, pass == passes, "pass {pass}");
        assert!(read || next.due(), "the rest is read at once");
    }
    let listed = |work: &Handle| {
        let state = work.conversations();
        let list = state.watched[&id].sent.clone().unwrap();
        list.pull_requests
            .iter()
            .map(|row| (row.number, row.pull_request.is_some()))
            .collect::<BTreeSet<_>>()
    };
    // Both are listed, their states still to come.
    assert_eq!(listed(&work), BTreeSet::from([(20, false), (21, false)]));
    assert_ne!(conversations.lookups.observe(), asked);

    // GitHub's answers have the list sent again, once.
    let forge = Arc::new(BatchForge::default());
    let gh = GitHubService::new("gh", forge.clone());
    let lookup = || polling::with_scope("conversation-backlog-test", || work.lookup_pass(&gh));
    let published = conversations.signal.observe();
    assert!(lookup().1);
    assert_ne!(conversations.signal.observe(), published);
    work.conversation_pass(&host, &mut files);
    assert_eq!(listed(&work), BTreeSet::from([(20, true), (21, true)]));

    // Nothing more is due, so the two threads leave each other alone.
    let published = conversations.signal.observe();
    let (next, asked) = lookup();
    assert!(!asked && !next.due());
    assert_eq!(conversations.signal.observe(), published);
    assert_eq!(forge.0.lock().unwrap().len(), 1);

    let record = host.lock().unwrap().chats.remove(&id).unwrap();
    let _ = record.handle().close();
}

/// Git can be slow on a large worktree, so what is already known of the
/// conversation is sent before its lines are counted, and again after.
#[test]
fn a_list_is_sent_before_git_measures_its_worktrees() {
    let host = crate::host::service::test_host();
    let work = Handle::idle(Arc::downgrade(&host));
    let conversation = TerminalId::new();
    let edited = PathBuf::from("/w/app/.worktrees/feat");
    let mut facts = facts("/w/app");
    let local = facts.project.as_mut().unwrap().local.as_mut().unwrap();
    // Clean, so its measure is known without running Git here.
    Arc::get_mut(local).unwrap().worktrees[1].dirty = Some(Default::default());
    let queue = Arc::new(DeliveryQueue::new(1, 16));
    let mut watched = Watched::new();
    watched.edited_in(edited.clone(), false, None);
    watched.facts = Some((0, Some(Arc::new(facts))));
    watched.watchers.insert(1, Arc::downgrade(&queue));
    work.conversations().watched.insert(conversation, watched);

    let mut files = files::Watches::new(|| {});
    // Git is left alone while there is more of the conversation to read.
    work.conversation_pass(&host, &mut files);
    assert!(work.conversations().measured.is_empty());
    work.conversations()
        .watched
        .get_mut(&conversation)
        .unwrap()
        .coverage = TranscriptCoverage::Complete;
    work.conversation_pass(&host, &mut files);
    // Made again, which is also later activity, it is measured again.
    {
        let mut state = work.conversations();
        let watched = state.watched.get_mut(&conversation).unwrap();
        let facts = Arc::get_mut(watched.facts.as_mut().unwrap().1.as_mut().unwrap()).unwrap();
        let local = facts.project.as_mut().unwrap().local.as_mut().unwrap();
        Arc::get_mut(local).unwrap().worktrees[1].created_at_unix_ms = Some(1);
    }
    work.conversation_pass(&host, &mut files);
    let remeasured = work.conversations().measured[&edited].fingerprint.clone();
    assert_eq!(remeasured.created_at_unix_ms, Some(1));

    queue.close_after_drain();
    let diffs = std::iter::from_fn(|| queue.pop())
        .map(|outbound| match outbound.into_message() {
            ServerMessage::ConversationPullRequests { pull_requests, .. } => {
                pull_requests.worktrees[0].diff
            }
            message => panic!("unexpected {message:?}"),
        })
        .collect::<Vec<_>>();
    // While it is read, once it is, with what Git said, and with the later
    // activity: its lines never go missing while Git counts them again.
    let counted = Some(DiffStat::default());
    assert_eq!(diffs, [None, None, counted, counted]);
}

#[test]
fn checkout_facts_change_with_what_a_left_behind_branch_reads() {
    let local = |ahead: u32| {
        let mut local = super::super::scan::Local::default();
        local.worktrees = vec![worktree("/w/app/.worktrees/feat", "feat")];
        local.worktrees[0].comparison = Some(crate::work::Comparison {
            base: "main".into(),
            ahead,
            behind: 0,
        });
        local
    };
    assert!(!checkout_facts_changed(Some(&local(0)), &local(0)));
    // A fetch moved the base, so its commits are now its own.
    assert!(checkout_facts_changed(Some(&local(0)), &local(1)));
    // A scan measured whether a merged head contains its commit.
    let mut measured = local(0);
    measured
        .ancestry
        .insert(("local".into(), "merged".into()), true);
    assert!(checkout_facts_changed(Some(&local(0)), &measured));
}

#[test]
fn invalid_branch_identity_is_displayed_with_escapes_without_a_forge_query() {
    let identity = ":6c65676163792dff";
    let mut facts = facts("/w/app");
    let project = facts.project.as_mut().unwrap();
    Arc::make_mut(project.local.as_mut().unwrap()).worktrees[0].branch = Some(identity.into());
    let mut watched = Watched::new();
    watched.edited_in(PathBuf::from("/w/app/src"), false, None);
    assert!(matches!(
        resolve(&branch(None, identity), &facts, &BTreeMap::new()),
        Resolved::Nothing
    ));
    let project = facts.project.as_ref().unwrap();
    let worktrees = edited_worktrees(&watched, project, &BTreeMap::new(), |_| None);
    assert_eq!(worktrees.len(), 1);
    assert_eq!(worktrees[0].branch.as_deref(), Some(r"legacy-\xFF"));
    assert!(worktrees[0].pull_request.is_none());
}

/// The conversation's row for #1, which it pushed.
fn pushed_row(
    facts: &Facts,
    observed: &BTreeMap<PullRequestKeyOrd, Observed>,
) -> ConversationPullRequest {
    let watched = watched(&[(
        Reference::PullRequest(key("me", 1)),
        Relation::Pushed,
        false,
    )]);
    assemble(
        &watched,
        Some(facts),
        observed,
        &BTreeMap::new(),
        None,
        &BTreeMap::new(),
        &bases::Heads::default(),
    )
    .pull_requests
    .into_iter()
    .find(|row| row.number == 1)
    .unwrap()
}

/// #1 as `state`, updated at `updated`, read at `at`.
fn observation(state: &str, updated: &str, at: u64) -> BTreeMap<PullRequestKeyOrd, Observed> {
    let mut found = listed(1, "feat", state);
    found.updated_at = updated.into();
    let mut read = observed_now(&found, now_unix_ms(), None);
    read.observed_at_unix_ms = Some(at);
    BTreeMap::from([(key("me", 1), read)])
}

#[test]
fn a_newer_observation_outranks_the_board_s_stale_listing() {
    let facts = facts("/w/app");
    let merged = observation("MERGED", "2026-11-02T00:00:00Z", 2_000);
    let row = pushed_row(&facts, &merged);
    assert_eq!(row.pull_request.unwrap().state, PullRequestState::Merged);
    assert_eq!(row.observed_at_unix_ms, Some(2_000));
}

#[test]
fn the_board_s_newer_listing_outranks_an_older_observation() {
    // GitHub's own date decides, though the observation was read later.
    let facts = facts("/w/app");
    let older = observation("CLOSED", "2026-10-31T00:00:00Z", 2_000);
    let row = pushed_row(&facts, &older);
    assert_eq!(row.pull_request.unwrap().state, PullRequestState::Open);
    assert_eq!(row.observed_at_unix_ms, Some(1_000));
}

#[test]
fn an_observation_by_another_account_shows_only_while_it_is_the_later_read() {
    let mut facts = facts("/w/app");
    let project = facts.project.as_mut().unwrap();
    Arc::make_mut(project.snapshot.as_mut().unwrap()).read = Some(Read::new("second", 1_000));
    let by = |account: &str, at| {
        // GitHub dates it later, whoever read it.
        let mut observed = observation("MERGED", "2026-11-02T00:00:00Z", at);
        let read = observed.get_mut(&key("me", 1)).unwrap();
        read.pull_request.as_mut().unwrap().read = Some(Read::new(account, at));
        observed
    };
    let state = |observed: &_| pushed_row(&facts, observed).pull_request.unwrap();
    assert_eq!(state(&by("second", 500)).state, PullRequestState::Merged);
    let listed = state(&by("first", 500));
    assert_eq!(listed.state, PullRequestState::Open);
    assert_eq!(listed.read, Some(Read::new("second", 1_000)));
    let looked_up = state(&by("first", 2_000));
    assert_eq!(looked_up.state, PullRequestState::Merged);
    assert_eq!(looked_up.read, Some(Read::new("first", 2_000)));
}

#[test]
fn of_two_reads_of_the_same_update_the_later_shows() {
    let facts = facts("/w/app");
    // Checks move without moving `updatedAt`, so each read has its own.
    let reread = |at| {
        let mut observed = observation("OPEN", "2026-11-01T00:00:00Z", at);
        observed
            .get_mut(&key("me", 1))
            .unwrap()
            .detail
            .checks
            .push(Check {
                name: "build".into(),
                workflow: "ci".into(),
                state: CheckState::Passed,
                url: String::new(),
            });
        observed
    };
    let row = pushed_row(&facts, &reread(2_000));
    assert_eq!(row.checks.len(), 1);
    assert_eq!(row.observed_at_unix_ms, Some(2_000));
    let row = pushed_row(&facts, &reread(500));
    assert!(row.checks.is_empty());
    assert_eq!(row.observed_at_unix_ms, Some(1_000));
}

#[test]
fn a_pull_request_looked_up_by_its_branch_is_as_old_as_that_lookup() {
    let mut facts = facts("/w/app");
    let project = facts.project.as_mut().unwrap();
    let snapshot = Arc::make_mut(project.snapshot.as_mut().unwrap());
    snapshot
        .others
        .insert("theirs".into(), listed(7, "theirs", "OPEN"));
    snapshot
        .others_read
        .insert("theirs".into(), Read::new("me", 400));
    let watched = watched(&[(
        Reference::PullRequest(key("me", 7)),
        Relation::Mentioned,
        false,
    )]);
    let list = assemble(
        &watched,
        Some(&facts),
        &BTreeMap::new(),
        &BTreeMap::new(),
        None,
        &BTreeMap::new(),
        &bases::Heads::default(),
    );
    let row = list
        .pull_requests
        .iter()
        .find(|row| row.number == 7)
        .unwrap();
    // The sync at 1 000 ms reused it.
    assert_eq!(row.observed_at_unix_ms, Some(400));
}

#[test]
fn a_missing_answer_does_not_bring_back_a_stale_listed_row() {
    let facts = facts("/w/app");
    let mut observed = observation("MERGED", "2026-11-02T00:00:00Z", 2_000);
    observed.get_mut(&key("me", 1)).unwrap().missing = true;
    let row = pushed_row(&facts, &observed);
    assert_eq!(row.pull_request.unwrap().state, PullRequestState::Merged);
}

#[test]
fn a_lookup_that_failed_goes_after_one_that_has_not() {
    let conversation = TerminalId::new();
    let mut state = State::default();
    state.watched.insert(
        conversation,
        watched(&[
            (
                Reference::PullRequest(key("me", 8)),
                Relation::Created,
                false,
            ),
            (
                Reference::PullRequest(key("me", 9)),
                Relation::Mentioned,
                false,
            ),
        ]),
    );
    let due = |state: &State| {
        state
            .due_lookups(
                &[conversation],
                &BTreeMap::from([(conversation, Some(Arc::new(facts("/w/app"))))]),
            )
            .0
            .into_iter()
            .filter_map(|(_, lookup)| match lookup {
                Lookup::PullRequest(key) => Some(key.number),
                Lookup::Branch { .. } => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(due(&state), [8, 9]);
    state.observed.insert(
        key("me", 8),
        Observed {
            failures: 1,
            checked: Instant::now().checked_sub(backoff(1)),
            ..Observed::default()
        },
    );
    assert_eq!(due(&state), [9, 8]);
}

#[test]
fn a_recovered_listing_ends_the_lookups_backoff() {
    let work = Handle::idle(Weak::new());
    work.conversations()
        .failed(&GitHubError::NoActiveAccount("github.com".into()));
    assert!(work.conversations().lookup_retry().is_some());
    work.conversations().observed.insert(
        key("me", 9),
        Observed {
            failures: 7,
            checked: Some(Instant::now()),
            ..Observed::default()
        },
    );
    work.listing_recovered();
    let state = work.conversations();
    assert!(state.lookup_retry().is_none());
    // What went unanswered in the outage is asked about again at once.
    let unanswered = &state.observed[&key("me", 9)];
    assert_eq!((unanswered.failures, unanswered.checked), (0, None));
    assert!(state.forge_error.is_none());
}

#[test]
fn an_open_pull_request_is_asked_about_itself_only_while_its_listing_fails() {
    let conversation = TerminalId::new();
    let mut state = State::default();
    state.watched.insert(
        conversation,
        watched(&[
            (
                Reference::PullRequest(key("me", 1)),
                Relation::Pushed,
                false,
            ),
            (
                Reference::PullRequest(key("me", 2)),
                Relation::Pushed,
                false,
            ),
        ]),
    );
    let due = |state: &State, error: Option<&str>| {
        let mut facts = facts("/w/app");
        facts.project.as_mut().unwrap().forge_error = error.map(str::to_owned);
        state
            .due_lookups(
                &[conversation],
                &BTreeMap::from([(conversation, Some(Arc::new(facts)))]),
            )
            .0
            .into_iter()
            .filter_map(|(_, lookup)| match lookup {
                Lookup::PullRequest(key) => Some(key.number),
                Lookup::Branch { .. } => None,
            })
            .collect::<Vec<_>>()
    };
    assert!(due(&state, None).is_empty(), "the listing keeps it current");
    // The merged #2 can wait for the listing.
    assert_eq!(due(&state, Some("gh: failed")), [1]);
    // A read just made answers until it is due again.
    state.observed = observation("MERGED", "2026-11-02T00:00:00Z", 2_000);
    assert!(due(&state, Some("gh: failed")).is_empty());
}

/// A conversation in `/w/app` that names #3, someone else's open pull
/// request from `their-branch` at `theirs`, and edits a worktree on
/// `rework`, a local branch at `mine`, `ahead` commits beyond the default
/// branch. The board does not list #3; looking it up read it.
fn rework(state: &str, ahead: u32) -> (Watched, Facts, BTreeMap<PullRequestKeyOrd, Observed>) {
    let mut facts = facts("/w/app");
    let project = facts.project.as_mut().unwrap();
    let mut local = (**project.local.as_ref().unwrap()).clone();
    let mut worktree = worktree("/w/app/.worktrees/rework", "rework");
    worktree.head = Some(crate::work::Head {
        oid: "mine".into(),
        committed_at_unix_ms: None,
    });
    worktree.comparison = Some(crate::work::Comparison {
        base: "main".into(),
        ahead,
        behind: 0,
    });
    local.worktrees.push(worktree);
    project.local = Some(Arc::new(local));
    let mut watched = watched(&[(Reference::Number(3), Relation::Mentioned, false)]);
    watched.apply(
        Scanned {
            found: vec![transcript::Found {
                signal: Signal {
                    reference: Reference::CurrentBranch {
                        directory: Some(".worktrees/rework/src".to_owned()),
                    },
                    relation: Relation::Edited,
                    directory: None,
                },
                by_subagent: false,
                origin: Default::default(),
            }],
            coverage: TranscriptCoverage::Complete,
            caught_up: false,
        },
        Some(&facts),
        &Places::default(),
    );
    let observed = BTreeMap::from([(key("me", 3), read_at(3, "theirs", state))]);
    (watched, facts, observed)
}

/// #`number`, as a lookup read it, with its head at `head`.
fn read_at(number: u64, head: &str, state: &str) -> Observed {
    let mut found = listed(number, "their-branch", state);
    found.head_ref_oid = head.into();
    observed_now(&found, now_unix_ms(), None)
}

fn rework_list(
    (watched, facts, observed): &(Watched, Facts, BTreeMap<PullRequestKeyOrd, Observed>),
    heads: &bases::Heads,
) -> ConversationPullRequests {
    assemble(
        watched,
        Some(facts),
        observed,
        &BTreeMap::new(),
        None,
        &BTreeMap::new(),
        heads,
    )
}

fn rework_rows(list: &ConversationPullRequests) -> (Vec<(u64, Relation)>, Vec<Option<u64>>) {
    (
        list.pull_requests
            .iter()
            .map(|row| (row.number, row.relation))
            .collect(),
        list.worktrees
            .iter()
            .map(|worktree| worktree.pull_request)
            .collect(),
    )
}

fn contains(answer: bases::Containment) -> bases::Heads {
    bases::Heads {
        contained: BTreeMap::from([(("theirs".to_owned(), "mine".to_owned()), answer)]),
        here: BTreeMap::new(),
        fetched: BTreeMap::new(),
    }
}

#[test]
fn a_branch_made_from_a_named_pull_request_lists_that_pull_request_with_its_worktree() {
    let reworked = rework("OPEN", 6);
    let (watched, facts, observed) = &reworked;
    // Git is asked about the worktree's commit against #3's head, once.
    let candidates = bases::candidates(watched, facts, observed, &BTreeMap::new());
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| candidate.question().pair())
            .collect::<Vec<_>>(),
        vec![("theirs".to_owned(), "mine".to_owned())]
    );
    // Until Git answers, the branch is listed alone and #3 only mentioned.
    let unanswered = rework_list(&reworked, &bases::Heads::default());
    assert_eq!(
        rework_rows(&unanswered),
        (vec![(3, Relation::Mentioned)], vec![None])
    );
    // Its commits are #3's and four more: #3 is the work, on that worktree.
    let list = rework_list(
        &reworked,
        &contains(bases::Containment::Answered {
            ahead: 4,
            behind: 0,
        }),
    );
    assert_eq!(
        rework_rows(&list),
        (vec![(3, Relation::Edited)], vec![Some(3)])
    );
    assert_eq!(list.worktrees[0].branch.as_deref(), Some("rework"));
    // The four are not on #3 yet.
    let row = list.pull_requests[0].pull_request.as_ref().unwrap();
    assert!(!row.contains_local_head);
    // #3's author pushed again since: it lacks the new commits, but the
    // two still share #3's.
    let list = rework_list(
        &reworked,
        &contains(bases::Containment::Answered {
            ahead: 4,
            behind: 2,
        }),
    );
    assert_eq!(
        rework_rows(&list),
        (vec![(3, Relation::Edited)], vec![Some(3)])
    );
    // Pushed to #3, whose head is the worktree's commit then, it is still
    // #3's work, with nothing left to push and nothing for Git to answer.
    let mut pushed = rework("OPEN", 6);
    pushed.2 = BTreeMap::from([(key("me", 3), read_at(3, "mine", "OPEN"))]);
    let list = rework_list(&pushed, &bases::Heads::default());
    assert_eq!(
        rework_rows(&list),
        (vec![(3, Relation::Edited)], vec![Some(3)])
    );
    let row = list.pull_requests[0].pull_request.as_ref().unwrap();
    assert!(row.contains_local_head);
}

#[test]
fn a_pull_request_listed_with_its_worktree_says_whether_its_head_holds_the_worktree_s_commits() {
    // `feat`, which #1 heads at `abc`, edited at `local`.
    let mut facts = facts("/w/app");
    let project = facts.project.as_mut().unwrap();
    let mut local = (**project.local.as_ref().unwrap()).clone();
    local.worktrees[1].head = Some(crate::work::Head {
        oid: "local".into(),
        committed_at_unix_ms: None,
    });
    project.local = Some(Arc::new(local));
    let mut watched = Watched::new();
    watched.apply(
        Scanned {
            found: vec![transcript::Found {
                signal: Signal {
                    reference: Reference::CurrentBranch {
                        directory: Some(".worktrees/feat/src".to_owned()),
                    },
                    relation: Relation::Edited,
                    directory: None,
                },
                by_subagent: false,
                origin: Default::default(),
            }],
            coverage: TranscriptCoverage::Complete,
            caught_up: false,
        },
        Some(&facts),
        &Places::default(),
    );
    let questions = bases::questions(&watched, &facts, &BTreeMap::new(), &BTreeMap::new())
        .iter()
        .map(|question| (question.path.to_owned(), question.pair()))
        .collect::<Vec<_>>();
    assert_eq!(
        questions,
        vec![(
            PathBuf::from("/w/app/.worktrees/feat"),
            ("abc".to_owned(), "local".to_owned())
        )]
    );
    let compared = |heads: &bases::Heads| {
        let list = assemble(
            &watched,
            Some(&facts),
            &BTreeMap::new(),
            &BTreeMap::new(),
            None,
            &BTreeMap::new(),
            heads,
        );
        assert_eq!(list.worktrees[0].pull_request, Some(1));
        let held = list.pull_requests[0]
            .pull_request
            .as_ref()
            .unwrap()
            .contains_local_head;
        let comparison = list.worktrees[0].head_comparison;
        assert_eq!(
            held,
            !comparison.is_some_and(|compared| compared.unpushed())
        );
        comparison
    };
    // Unknown is not claimed either way.
    assert_eq!(compared(&bases::Heads::default()), None);
    let answer = |answer| bases::Heads {
        contained: BTreeMap::from([(("abc".to_owned(), "local".to_owned()), answer)]),
        here: BTreeMap::new(),
        fetched: BTreeMap::new(),
    };
    let comparison = |unpushed, unpulled| Some(crate::work::HeadComparison { unpushed, unpulled });
    let answered = |ahead, behind| answer(bases::Containment::Answered { ahead, behind });
    assert_eq!(
        compared(&answered(2, 0)),
        comparison(Some(true), Some(false))
    );
    assert_eq!(
        compared(&answered(0, 3)),
        comparison(Some(false), Some(true))
    );
    assert_eq!(
        compared(&answered(2, 3)),
        comparison(Some(true), Some(true))
    );
    // #1's head is not here, pushed from elsewhere: it has commits not
    // pulled, and what was not pushed is unknown.
    let absent = answer(bases::Containment::Unanswered {
        at: Instant::now(),
        absent: true,
    });
    assert_eq!(compared(&absent), comparison(None, Some(true)));
    // A failure that says nothing claims nothing.
    let failed = answer(bases::Containment::Unanswered {
        at: Instant::now(),
        absent: false,
    });
    assert_eq!(compared(&failed), None);
}

#[test]
fn a_reworked_pull_request_its_author_pushed_to_from_elsewhere_stays_the_work() {
    let reworked = rework("OPEN", 6);
    let k3 = key("me", 3);
    // Git answered for #3's head `theirs`, then #3's author pushed `newer`,
    // which is not here.
    let mut heads = contains(bases::Containment::Answered {
        ahead: 1,
        behind: 0,
    });
    let question = |reworked: &(Watched, Facts, BTreeMap<PullRequestKeyOrd, Observed>)| {
        let (watched, facts, observed) = reworked;
        bases::questions(watched, facts, observed, &BTreeMap::new())
            .iter()
            .map(|question| (question.key.clone(), question.pair()))
            .collect::<Vec<_>>()
    };
    let (watched, facts, observed) = &reworked;
    heads.note_here(&bases::questions(
        watched,
        facts,
        observed,
        &BTreeMap::new(),
    ));
    assert_eq!(heads.here.get(&k3).map(String::as_str), Some("theirs"));
    let mut moved = rework("OPEN", 6);
    moved.2 = BTreeMap::from([(k3.clone(), read_at(3, "newer", "OPEN"))]);
    assert_eq!(
        question(&moved),
        vec![(k3.clone(), ("newer".to_owned(), "mine".to_owned()))]
    );
    // Before Git is asked about `newer`, the worktree is still compared by
    // `theirs`.
    let list = rework_list(&moved, &heads);
    assert_eq!(
        rework_rows(&list),
        (vec![(3, Relation::Edited)], vec![Some(3)])
    );
    // Git does not have `newer`: #3 stays the work, what was not pushed to
    // `theirs` is still not on #3, and #3 has commits not pulled here.
    heads.contained.insert(
        ("newer".to_owned(), "mine".to_owned()),
        bases::Containment::Unanswered {
            at: Instant::now(),
            absent: true,
        },
    );
    let list = rework_list(&moved, &heads);
    assert_eq!(
        rework_rows(&list),
        (vec![(3, Relation::Edited)], vec![Some(3)])
    );
    assert_eq!(
        list.worktrees[0].head_comparison,
        Some(crate::work::HeadComparison {
            unpushed: Some(true),
            unpulled: Some(true),
        })
    );
    // Both pairs stay asked about, and kept, while `newer` is not here.
    let (watched, facts, observed) = &moved;
    let questions = bases::questions(watched, facts, observed, &BTreeMap::new());
    assert_eq!(
        heads.pairs(&questions[0]),
        vec![
            ("newer".to_owned(), "mine".to_owned()),
            ("theirs".to_owned(), "mine".to_owned())
        ]
    );
    heads.retain(&questions);
    assert_eq!(heads.contained.len(), 2);
    assert_eq!(heads.here.get(&k3).map(String::as_str), Some("theirs"));
    // Once fetched and answered, `newer` is the head compared by.
    heads.contained.insert(
        ("newer".to_owned(), "mine".to_owned()),
        bases::Containment::Answered {
            ahead: 1,
            behind: 2,
        },
    );
    heads.note_here(&questions);
    heads.retain(&questions);
    assert_eq!(heads.here.get(&k3).map(String::as_str), Some("newer"));
    assert_eq!(
        heads.contained.keys().collect::<Vec<_>>(),
        [&("newer".to_owned(), "mine".to_owned())]
    );
    // The rework pushed to #3 before its author pushed again: nothing of the
    // worktree's is missing from #3, only #3's from it.
    let mut pushed_then_moved = bases::Heads::default();
    pushed_then_moved.here.insert(k3.clone(), "mine".to_owned());
    pushed_then_moved.contained.insert(
        ("newer".to_owned(), "mine".to_owned()),
        bases::Containment::Unanswered {
            at: Instant::now(),
            absent: true,
        },
    );
    let list = rework_list(&moved, &pushed_then_moved);
    assert_eq!(list.worktrees[0].pull_request, Some(3));
    assert_eq!(
        list.worktrees[0].head_comparison,
        Some(crate::work::HeadComparison {
            unpushed: Some(false),
            unpulled: Some(true),
        })
    );
}

fn pair(pull_request_head: &str, head: &str) -> (String, String) {
    (pull_request_head.to_owned(), head.to_owned())
}

/// #3 as [`rework`] has it, its author since having pushed `newer`, which
/// is not here, and the rework having been compared with `theirs`.
fn moved() -> (
    (Watched, Facts, BTreeMap<PullRequestKeyOrd, Observed>),
    bases::Heads,
) {
    let mut reworked = rework("OPEN", 6);
    let mut heads = bases::Heads::default();
    heads.here.insert(key("me", 3), "theirs".to_owned());
    heads.contained.insert(
        pair("theirs", "mine"),
        bases::Containment::Answered {
            ahead: 1,
            behind: 0,
        },
    );
    reworked.2 = BTreeMap::from([(key("me", 3), read_at(3, "newer", "OPEN"))]);
    (reworked, heads)
}

#[derive(Default)]
struct Git {
    answers: BTreeMap<(String, String), bases::Containment>,
    fetched: Option<String>,
    asked: Vec<(String, String)>,
}

impl bases::Git for Git {
    fn containment(&mut self, _: &Path, pull_request_head: &str, head: &str) -> bases::Containment {
        let asked = pair(pull_request_head, head);
        self.asked.push(asked.clone());
        self.answers
            .get(&asked)
            .copied()
            .unwrap_or(bases::Containment::Unanswered {
                at: Instant::now(),
                absent: true,
            })
    }

    fn fetched(&mut self, _: &Path, branch: &bases::Branch) -> Option<String> {
        assert_eq!(branch.name, "their-branch");
        self.fetched.clone()
    }
}

#[test]
fn a_moved_head_not_asked_about_yet_keeps_what_stands_in_for_it() {
    let (moved, mut heads) = moved();
    let (watched, facts, observed) = &moved;
    let questions = bases::questions(watched, facts, observed, &BTreeMap::new());
    // Pruned between reading `newer` and asking Git about it.
    heads.retain(&questions);
    assert!(heads.contained.contains_key(&pair("theirs", "mine")));
    drop(questions);
    let list = rework_list(&moved, &heads);
    assert_eq!(
        rework_rows(&list),
        (vec![(3, Relation::Edited)], vec![Some(3)])
    );
}

#[test]
fn git_is_asked_about_a_moved_head_then_what_stands_in_for_it() {
    let (moved, mut heads) = moved();
    // Pruned before, as when a pass ran out of questions.
    heads.contained.clear();
    let (watched, facts, observed) = &moved;
    let questions = bases::questions(watched, facts, observed, &BTreeMap::new());
    let due = heads.due(&questions, Instant::now());
    assert_eq!(
        due.iter().map(|due| &due.pair).collect::<Vec<_>>(),
        [&pair("newer", "mine"), &pair("theirs", "mine")]
    );
    // The rework was since pushed to #3's branch from here.
    let mut git = Git {
        answers: BTreeMap::from([
            (
                pair("theirs", "mine"),
                bases::Containment::Answered {
                    ahead: 1,
                    behind: 0,
                },
            ),
            (
                pair("pushed", "mine"),
                bases::Containment::Answered {
                    ahead: 0,
                    behind: 0,
                },
            ),
        ]),
        fetched: Some("pushed".to_owned()),
        ..Git::default()
    };
    let more = bases::ask(due, 8, &mut git, |asked, answer, fetched| {
        heads.record(asked, answer, fetched)
    });
    assert!(!more);
    assert_eq!(
        git.asked,
        [
            pair("theirs", "mine"),
            pair("newer", "mine"),
            pair("pushed", "mine")
        ]
    );
    drop(questions);
    let list = rework_list(&moved, &heads);
    assert_eq!(list.worktrees[0].pull_request, Some(3));
    assert_eq!(
        list.worktrees[0].head_comparison,
        Some(crate::work::HeadComparison {
            unpushed: Some(false),
            unpulled: Some(true),
        })
    );
}

#[test]
fn git_is_asked_the_user_s_own_first_each_pair_once_and_a_few_a_pass() {
    let due = |priority, pull_request_head: &str| bases::Due {
        priority,
        pair: pair(pull_request_head, "mine"),
        path: PathBuf::from("/w/app/.worktrees/rework"),
        key: key("me", 3),
        branch: None,
    };
    let (_, heads) = moved();
    let ask = |limit| {
        let mut heads = bases::Heads {
            here: heads.here.clone(),
            ..bases::Heads::default()
        };
        let mut git = Git::default();
        // `newer` is not here, so `theirs` is asked about next, once.
        let more = bases::ask(
            vec![due(1, "theirs"), due(2, "other"), due(u64::MAX, "newer")],
            limit,
            &mut git,
            |asked, answer, fetched| heads.record(asked, answer, fetched),
        );
        (git.asked, more)
    };
    assert_eq!(
        ask(8),
        (
            vec![
                pair("newer", "mine"),
                pair("theirs", "mine"),
                pair("other", "mine")
            ],
            false
        )
    );
    assert_eq!(ask(1), (vec![pair("newer", "mine")], true));
    // Of questions, the user's own pull requests' go first.
    let (moved, _) = moved();
    let (watched, facts, observed) = &moved;
    let mut questions = bases::questions(watched, facts, observed, &BTreeMap::new());
    let mut own = questions[0].clone();
    own.pull_request_head = "own";
    own.priority = u64::MAX;
    questions.push(own);
    let due = bases::Heads::default().due(&questions, Instant::now());
    assert_eq!(due.last().unwrap().pair, pair("own", "mine"));
}

#[test]
fn a_pull_request_a_worktree_builds_on_is_read_as_often_as_one_worked_on() {
    let (watched, facts, mut observed) = rework("OPEN", 6);
    // #3 was read two minutes ago: due again if worked on, not if merely
    // mentioned.
    observed.get_mut(&key("me", 3)).unwrap().checked =
        Instant::now().checked_sub(Duration::from_secs(120));
    let conversation = TerminalId::new();
    let facts = BTreeMap::from([(conversation, Some(Arc::new(facts)))]);
    let mut state = State {
        watched: BTreeMap::from([(conversation, watched)]),
        observed,
        ..State::default()
    };
    let due = |state: &State| {
        state
            .due_lookups(&[conversation], &facts)
            .0
            .into_iter()
            .filter_map(|(relation, lookup)| match lookup {
                Lookup::PullRequest(key) => Some((relation, key.number)),
                Lookup::Branch { .. } => None,
            })
            .collect::<Vec<_>>()
    };
    assert!(due(&state).is_empty());
    state.heads = contains(bases::Containment::Answered {
        ahead: 1,
        behind: 0,
    });
    assert_eq!(due(&state), [(Relation::Edited, 3)]);
}

#[test]
fn a_branch_is_not_another_pull_request_s_work_without_that_pull_request_s_own_commits() {
    let alone = (vec![(3, Relation::Mentioned)], vec![None]);
    // None of its commits beyond the default branch are #3's.
    let list = rework_list(
        &rework("OPEN", 6),
        &contains(bases::Containment::Answered {
            ahead: 6,
            behind: 2,
        }),
    );
    assert_eq!(rework_rows(&list), alone);
    // #3's head is on the default branch already: everything the worktree
    // adds is its own.
    let list = rework_list(
        &rework("OPEN", 4),
        &contains(bases::Containment::Answered {
            ahead: 4,
            behind: 0,
        }),
    );
    assert_eq!(rework_rows(&list), alone);
    // A finished pull request is not asked about.
    let (watched, facts, observed) = rework("MERGED", 6);
    assert!(bases::candidates(&watched, &facts, &observed, &BTreeMap::new()).is_empty());
}

#[test]
fn a_branch_heading_its_own_pull_request_is_not_asked_about_another() {
    let (mut watched, facts, observed) = rework("OPEN", 6);
    // Editing `feat`, which heads #1, is #1's work whatever else it builds on.
    watched.apply(
        Scanned {
            found: vec![transcript::Found {
                signal: Signal {
                    reference: Reference::CurrentBranch {
                        directory: Some(".worktrees/feat".to_owned()),
                    },
                    relation: Relation::Edited,
                    directory: None,
                },
                by_subagent: false,
                origin: Default::default(),
            }],
            coverage: TranscriptCoverage::Complete,
            caught_up: false,
        },
        Some(&facts),
        &Places::default(),
    );
    let mut facts = facts;
    let project = facts.project.as_mut().unwrap();
    let mut local = (**project.local.as_ref().unwrap()).clone();
    local.worktrees[1].head = Some(crate::work::Head {
        oid: "feature".into(),
        committed_at_unix_ms: None,
    });
    local.worktrees[1].comparison = Some(crate::work::Comparison {
        base: "main".into(),
        ahead: 9,
        behind: 0,
    });
    project.local = Some(Arc::new(local));
    // Nor is a branch stacked on `feat` #1's work: only #3 is asked about,
    // and only for the rework.
    let asked = bases::candidates(&watched, &facts, &observed, &BTreeMap::new())
        .iter()
        .map(|candidate| (candidate.path.to_owned(), candidate.key.number))
        .collect::<Vec<_>>();
    assert_eq!(asked, vec![(PathBuf::from("/w/app/.worktrees/rework"), 3)]);
}

#[test]
fn of_two_pull_requests_a_branch_builds_on_the_nearest_is_its_work() {
    let mut reworked = rework("OPEN", 6);
    // #4 is stacked on #3, and the rework on #4.
    reworked
        .2
        .insert(key("me", 4), read_at(4, "stacked", "OPEN"));
    reworked.0.record(transcript::Found {
        signal: Signal {
            reference: Reference::Number(4),
            relation: Relation::Mentioned,
            directory: None,
        },
        by_subagent: false,
        origin: Default::default(),
    });
    let mut contained = contains(bases::Containment::Answered {
        ahead: 4,
        behind: 0,
    });
    contained.contained.insert(
        ("stacked".to_owned(), "mine".to_owned()),
        bases::Containment::Answered {
            ahead: 1,
            behind: 0,
        },
    );
    let list = rework_list(&reworked, &contained);
    assert_eq!(list.worktrees[0].pull_request, Some(4));
    assert!(
        list.pull_requests
            .iter()
            .any(|row| row.number == 4 && row.relation == Relation::Edited)
    );
    assert!(
        list.pull_requests
            .iter()
            .any(|row| row.number == 3 && row.relation == Relation::Mentioned)
    );
}

#[test]
fn git_here_says_a_head_is_absent_and_reads_the_branch_its_remote_fetched() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let run = |arguments: &[&str]| {
        let output = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(arguments)
            .current_dir(path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    run(&["init", "-q"]);
    run(&["commit", "-q", "--allow-empty", "-m", "base"]);
    let base = run(&["rev-parse", "HEAD"]);
    run(&["commit", "-q", "--allow-empty", "-m", "mine"]);
    let mine = run(&["rev-parse", "HEAD"]);
    run(&["remote", "add", "origin", "https://github.com/me/app.git"]);
    run(&["remote", "add", "fork", "git@github.com:octo/repo.git"]);
    run(&["update-ref", "refs/remotes/origin/their-branch", &base]);
    run(&["update-ref", "refs/remotes/fork/their-branch", &mine]);
    let git = crate::repository::RepositoryService::system("git");
    let cancellation = crate::repository::CancellationToken::new();
    let mut asking = Asking {
        git: &git,
        cancellation: &cancellation,
    };
    use bases::Git as _;
    assert_eq!(
        asking.containment(path, &base, &mine),
        bases::Containment::Answered {
            ahead: 1,
            behind: 0,
        }
    );
    let absent = "4747474747474747474747474747474747474747";
    assert!(matches!(
        asking.containment(path, absent, &mine),
        bases::Containment::Unanswered { absent: true, .. }
    ));
    let branch = |owner: &str| bases::Branch {
        repository: crate::github_identity::GitHubRepoKey::new("github.com", None, owner, "repo")
            .unwrap(),
        name: "their-branch".to_owned(),
    };
    // Only a remote naming the branch's repository says what it holds.
    assert_eq!(asking.fetched(path, &branch("octo")), Some(mine));
    assert_eq!(asking.fetched(path, &branch("someone")), None);
}

/// A bare `#N` may name an issue as well as a pull request: the same batched
/// read answers both, and the list carries the issues, with their state, for
/// the chat to link, most recently named first.
#[test]
fn issues_named_by_number_are_read_with_the_pull_requests_and_listed_apart() {
    let bare = |number| Reference::Bare {
        number,
        message: Box::default(),
        numbered: false,
    };
    let watched = watched(&[
        (bare(10), Relation::Mentioned, false),
        (bare(951), Relation::Mentioned, false),
        (bare(901), Relation::Mentioned, false),
        (bare(13), Relation::Mentioned, false),
    ]);
    let conversation = TerminalId::new();
    let facts = BTreeMap::from([(conversation, Some(Arc::new(facts("/w/app"))))]);
    let work = Handle::idle(Weak::new());
    work.conversations().watched.insert(conversation, watched);
    let lookups = work.conversations().due_lookups(&[conversation], &facts).0;
    assert_eq!(lookups.len(), 4);

    let forge = Arc::new(BatchForge::default());
    let gh = GitHubService::new("gh", forge.clone());
    polling::with_scope("conversation-issues-test", || {
        work.run_lookups(&gh, lookups)
    });
    // Issues and pull requests share one request, at one point.
    let commands = forge.0.lock().unwrap().clone();
    assert_eq!(commands.len(), 1, "{commands:#?}");
    assert!(commands[0].contains("issueOrPullRequest(number:"));

    let state = work.conversations();
    let list = assemble(
        &state.watched[&conversation],
        facts[&conversation].as_deref(),
        &state.observed,
        &state.branches,
        None,
        &BTreeMap::new(),
        &bases::Heads::default(),
    );
    assert_eq!(rows(&list), vec![(10, Relation::Mentioned, false, false)]);
    let issues = list
        .issues
        .iter()
        .map(|issue| {
            (
                issue.number,
                issue.state,
                issue.title.as_str(),
                issue.url.as_str(),
                issue.author.as_deref(),
                issue.observed_at_unix_ms.is_some(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        issues,
        [
            (
                901,
                crate::work::IssueState::Open,
                "Issue 901",
                "https://github.com/me/repo/issues/901",
                Some("reporter"),
                true,
            ),
            (
                951,
                crate::work::IssueState::NotPlanned,
                "Issue 951",
                "https://github.com/me/repo/issues/951",
                Some("reporter"),
                true,
            ),
        ]
    );
    // An issue is read again as a mention is, not each pass.
    assert!(state.observed[&key("me", 13)].missing);
    drop(state);
    assert!(
        work.conversations()
            .due_lookups(&[conversation], &facts)
            .0
            .is_empty()
    );
}

/// An issue's address in prose is read in the same batched request as a
/// number, one per repository, and listed as the issue it names, or as the
/// pull request GitHub says its number is. Until GitHub says, it is listed
/// as neither, as a bare number is not.
#[test]
fn issues_named_by_address_are_read_in_batches_and_listed_as_what_they_are() {
    let watched = watched(&[
        (Reference::Issue(key("me", 902)), Relation::Mentioned, false),
        (Reference::Issue(key("me", 20)), Relation::Mentioned, false),
        (Reference::Number(901), Relation::Mentioned, false),
        (
            Reference::Issue(key("octo", 903)),
            Relation::Mentioned,
            false,
        ),
        // Another forge's, which `gh` can't read, is not asked about.
        (
            Reference::Issue(PullRequestKeyOrd {
                repository: RepoKeyOrd {
                    host: "codeberg.org".into(),
                    port: None,
                    owner: "octo".into(),
                    name: "repo".into(),
                },
                number: 904,
            }),
            Relation::Mentioned,
            false,
        ),
    ]);
    let conversation = TerminalId::new();
    let facts = BTreeMap::from([(conversation, Some(Arc::new(facts("/w/app"))))]);
    let work = Handle::idle(Weak::new());
    work.conversations().watched.insert(conversation, watched);
    let assembled = |work: &Handle| {
        let state = work.conversations();
        assemble(
            &state.watched[&conversation],
            facts[&conversation].as_deref(),
            &state.observed,
            &state.branches,
            None,
            &BTreeMap::new(),
            &bases::Heads::default(),
        )
    };
    let unread = assembled(&work);
    assert!(unread.pull_requests.is_empty() && unread.issues.is_empty());

    let lookups = work.conversations().due_lookups(&[conversation], &facts).0;
    assert_eq!(lookups.len(), 4);
    let forge = Arc::new(BatchForge::default());
    let gh = GitHubService::new("gh", forge.clone());
    polling::with_scope("conversation-issue-addresses-test", || {
        work.run_lookups(&gh, lookups)
    });
    let commands = forge.0.lock().unwrap().clone();
    assert_eq!(commands.len(), 2, "{commands:#?}");
    assert!(
        commands
            .iter()
            .all(|command| command.contains("issueOrPullRequest(number:"))
    );

    let list = assembled(&work);
    assert_eq!(rows(&list), vec![(20, Relation::Mentioned, false, false)]);
    let issues = list
        .issues
        .iter()
        .map(|issue| (issue.repository.owner.as_str(), issue.number))
        .collect::<BTreeSet<_>>();
    assert_eq!(
        issues,
        BTreeSet::from([("me", 901), ("me", 902), ("octo", 903)])
    );
    assert!(
        work.conversations()
            .due_lookups(&[conversation], &facts)
            .0
            .is_empty()
    );
}

#[test]
fn merged_pull_request_carries_changed_files_from_snapshot_and_observation() {
    // 1. Observed path (`Newest::Observed`):
    let mut found = listed(1, "feat", "MERGED");
    found.additions = Some(14);
    found.deletions = Some(5);
    found.changed_files = Some(6);
    let observed = BTreeMap::from([(key("me", 1), observed_now(&found, now_unix_ms(), None))]);
    let row = pushed_row(&facts("/w/app"), &observed);
    assert_eq!(row.changed_files, Some(6));
    assert_eq!(
        row.diff,
        Some(DiffStat {
            additions: 14,
            deletions: 5,
        })
    );

    // 2. Snapshot path (`Newest::Listed`) with empty observations:
    let mut listed_facts = facts("/w/app");
    let mut merged = listed(2, "old", "MERGED");
    merged.additions = Some(9);
    merged.deletions = Some(2);
    merged.changed_files = Some(3);
    let snapshot = listed_facts
        .project
        .as_mut()
        .unwrap()
        .snapshot
        .as_mut()
        .unwrap();
    Arc::make_mut(snapshot).pull_requests = vec![merged];
    let watched = watched(&[(
        Reference::PullRequest(key("me", 2)),
        Relation::Created,
        false,
    )]);
    let assembled = assemble(
        &watched,
        Some(&listed_facts),
        &BTreeMap::new(),
        &BTreeMap::new(),
        None,
        &BTreeMap::new(),
        &bases::Heads::default(),
    );
    let snapshot_row = assembled
        .pull_requests
        .iter()
        .find(|row| row.number == 2)
        .unwrap();
    assert_eq!(snapshot_row.changed_files, Some(3));
    assert_eq!(
        snapshot_row.diff,
        Some(DiffStat {
            additions: 9,
            deletions: 2,
        })
    );
}

/// An automation's run stops being hosted when it ends, so its page lists the
/// work it did from what the automation saved of its chat. Any other session
/// the daemon doesn't host is still refused.
#[test]
fn an_ended_automation_run_still_lists_its_work() {
    use crate::{
        agent_execution::{Destination, HostedSession, Origin, Spec, Submit, Surface, Target},
        model::LaunchRecipe,
    };
    let host = crate::host::service::test_host();
    let work = Handle::idle(Arc::downgrade(&host));
    let home = tempfile::Builder::new()
        .prefix("cagents-conversations-ended-")
        .tempdir()
        .unwrap();
    let root = home.path().canonicalize().unwrap();
    let project = root.join("project");
    std::fs::create_dir(&project).unwrap();
    let mut registry = crate::host::model::Registry::at(&root.join("model.sqlite3")).unwrap();
    registry
        .apply(&crate::workspace_model::ModelEdit::OpenProject {
            repository: project.clone(),
            name: "Fixture".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let mut ended = |origin: Origin, provider: Provider| {
        let session_id = uuid::Uuid::new_v4().to_string();
        let accepted = registry
            .submit_agent(
                &origin,
                &Submit {
                    name: None,
                    destination: Destination::New(Spec {
                        provider,
                        account: None,
                        target: Target {
                            repository: project.clone(),
                            directory: project.clone(),
                            placement: None,
                        },
                        surface: Surface::Chat,
                        model: None,
                        permission_mode: None,
                        reasoning_effort: None,
                    }),
                    prompt: "Label the new issues".into(),
                    idempotency_key: session_id.clone(),
                },
                1,
            )
            .unwrap();
        let id = TerminalId::new();
        registry
            .bind_agent(
                accepted.agent.id,
                None,
                HostedSession::Chat(crate::chat::Session {
                    id,
                    launch: crate::chat::Launch {
                        provider,
                        recipe: LaunchRecipe {
                            program: "claude".into(),
                            arguments: Vec::new(),
                            working_directory: project.clone(),
                            environment: [("HOME".into(), root.to_string_lossy().into_owned())]
                                .into(),
                            unset_environment: Default::default(),
                        },
                        session_id: Some(session_id.clone()),
                        draft_model: None,
                    },
                    proof: Some(host.proof_arc().as_ref().clone()),
                    terminal: None,
                    owned_codex_listener: None,
                    native_continuity: Default::default(),
                }),
            )
            .unwrap();
        (id, session_id)
    };
    let automation = || Origin::Automation {
        id: uuid::Uuid::new_v4(),
    };
    let (run, session) = ended(automation(), Provider::Claude);
    let (recorded, _) = ended(automation(), Provider::Antigravity);
    let (own, _) = ended(Origin::User, Provider::Claude);
    host.services()
        .set_execution_registry(Some(Arc::new(crate::host::model::RegistryMutex::new(
            "registry", registry,
        ))));

    let key: String = project
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let transcripts = root.join(".claude/projects").join(key);
    std::fs::create_dir_all(&transcripts).unwrap();
    std::fs::write(
        transcripts.join(format!("{session}.jsonl")),
        mention(4) + &mention(7),
    )
    .unwrap();

    let queue = Arc::new(DeliveryQueue::new(1, 16));
    let watch = |id| work.watch_conversation(&host, 1, id, Arc::downgrade(&queue));
    for refused in [recorded, own, TerminalId::new()] {
        let error = watch(refused).unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::InvalidRequest);
    }
    watch(run).unwrap();
    work.conversation_pass(&host, &mut files::Watches::new(|| {}));
    let state = work.conversations();
    assert_eq!(numbers(&state.watched[&run]), [4, 7]);
    assert_eq!(state.watched[&run].coverage, TranscriptCoverage::Complete);
}

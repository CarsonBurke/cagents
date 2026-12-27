//! What is said of a pull request or card on a real repository's board, and
//! when GitHub is asked about it.

use super::{
    super::tests::{
        Daemon, FIRST, SECOND, append, at, list, printed, pull_request, pushed, ran, sent, stamp,
        unmerged,
    },
    *,
};
use crate::{
    agent::Provider,
    github::polling,
    model::ProjectKind,
    repository::{CancellationToken, CommandSpec, ProcessFailure, ProcessOutput},
    work::{PullRequestState, Relation, Review},
    workspace_model::ModelEdit,
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// GitHub as a pull request is read from it by its number: it has the pull
/// requests `known`, and can't be reached while it is `down`.
#[derive(Default)]
struct GitHub {
    known: Vec<Value>,
    down: bool,
    asked: Mutex<Vec<String>>,
}

impl GitHub {
    fn with(known: Vec<Value>) -> Arc<Self> {
        Arc::new(Self {
            known,
            ..Self::default()
        })
    }

    /// The pull requests it was asked about.
    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

impl ProcessExecutor for GitHub {
    fn execute(
        &self,
        command: &CommandSpec,
        _: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        let arguments = command
            .arguments
            .iter()
            .map(|argument| argument.to_str().unwrap())
            .collect::<Vec<_>>();
        let value = |name: &str| {
            arguments
                .iter()
                .find_map(|argument| argument.strip_prefix(name))
                .unwrap_or_else(|| panic!("gh {}", arguments.join(" ")))
        };
        let number = value("p0=");
        self.asked
            .lock()
            .unwrap()
            .push(format!("{}/{}#{number}", value("owner="), value("name=")));
        let known = self
            .known
            .iter()
            .find(|known| known["number"].as_u64() == number.parse().ok());
        let (stdout, stderr) = match known {
            _ if self.down => (String::new(), "error connecting to api.github.com"),
            Some(known) => {
                let mut known = known.clone();
                known["__typename"] = json!("PullRequest");
                let answer = json!({"data": {"repository": {"p0": known}}});
                (answer.to_string(), "")
            }
            None => {
                let answer = json!({
                    "data": {"repository": {"p0": null}},
                    "errors": [{"type": "NOT_FOUND", "path": ["repository", "p0"]}],
                });
                (answer.to_string(), "gh: Could not resolve to a PullRequest")
            }
        };
        let success = stderr.is_empty();
        Ok(ProcessOutput {
            success,
            exit_code: Some(i32::from(!success)),
            signal: None,
            stdout: stdout.into_bytes(),
            stderr: stderr.into(),
        })
    }
}

fn show(daemon: &Daemon, github: &Arc<GitHub>, subject: &str) -> Result<Shown, String> {
    let asked = Asked {
        scope: Scope::All,
        subject: Subject::parse(subject),
    };
    let gh = GitHubService::new("gh", Arc::clone(github));
    polling::with_scope("work-show-test", || {
        daemon.work.show_from(&daemon.host, &asked, &gh)
    })
}

/// GitHub listed the project's pull requests `ago_ms` ago.
fn listed(daemon: &Daemon, ago_ms: u64) {
    let mut shared = daemon.work.shared();
    let tracked = shared.projects.get_mut(&daemon.repository()).unwrap();
    tracked.forge = Forge::Synced {
        at_unix_ms: now_unix_ms() - ago_ms,
        error: None,
    };
}

fn state(shown: &Shown) -> Option<PullRequestState> {
    shown.pull_request.as_ref()?.state
}

#[test]
fn a_pull_request_is_found_by_each_of_its_names() {
    let mut daemon = Daemon::new();
    listed(&daemon, 0);
    let maker = daemon.open(Provider::Claude, FIRST);
    append(&daemon.claude(FIRST), &pushed(1));
    daemon.turn(maker);
    let reviewer = daemon.open(Provider::Claude, SECOND);
    append(
        &daemon.claude(SECOND),
        &ran(5, &daemon.login(), "gh pr review 7 --approve", ""),
    );
    daemon.turn(reviewer);

    let github = GitHub::with(Vec::new());
    let login = daemon.login();
    for subject in [
        "7",
        "me/repo#7",
        "https://github.com/me/repo/pull/7",
        "fix/login",
        login.to_str().unwrap(),
    ] {
        let shown = show(&daemon, &github, subject).unwrap();
        assert_eq!(state(&shown), Some(PullRequestState::Open), "{subject}");
        assert_eq!(shown.project.unwrap().name, "app", "{subject}");
        assert_eq!(shown.branch.as_deref(), Some("fix/login"), "{subject}");
        assert_eq!(shown.worktree.as_ref(), Some(&login), "{subject}");
        assert_eq!(shown.pull_request.unwrap().number, 7, "{subject}");
        assert_eq!(shown.holder.unwrap().session, maker, "{subject}");
        // Who reviewed it later worked on it too, but doesn't hold it.
        let others = shown
            .others
            .iter()
            .map(|other| (other.session, other.relation))
            .collect::<Vec<_>>();
        assert_eq!(others, [(reviewer, Relation::Reviewed)], "{subject}");
        assert_eq!(shown.forge_error, None, "{subject}");
    }
    // GitHub listed it just now.
    assert!(github.asked().is_empty());
}

#[test]
fn github_is_asked_about_a_pull_request_listed_a_while_ago() {
    let mut daemon = Daemon::new();
    listed(&daemon, 2 * LISTED_FOR_MS);
    let maker = daemon.open(Provider::Claude, FIRST);
    append(&daemon.claude(FIRST), &pushed(9));
    daemon.turn(maker);
    // Its branch was used again after it merged.
    let later = daemon.open(Provider::Claude, SECOND);
    append(&daemon.claude(SECOND), &pushed(11));
    daemon.turn(later);
    let merged = json!({"state": "MERGED", "mergedAt": stamp(10)});
    let github = GitHub::with(vec![printed(7, "me", "fix/login", merged)]);
    for _ in 0..2 {
        let shown = show(&daemon, &github, "#7").unwrap();
        assert_eq!(state(&shown), Some(PullRequestState::Merged));
        assert_eq!(shown.holder.unwrap().session, maker);
        assert!(shown.others.is_empty());
    }
    // What it answered is good for a while.
    assert_eq!(github.asked(), ["me/repo#7"]);
}

/// It is what the project's board says, so nobody has to read that for it,
/// unless GitHub was asked about the pull request since.
#[test]
fn an_open_pull_request_says_whether_it_merges() {
    let daemon = Daemon::new();
    let list_as = |more| {
        let listed = pull_request(7, "me", "fix/login", more);
        list(&daemon.work, &daemon.repository(), vec![listed]);
    };
    let merges = |github: &Arc<GitHub>, subject: &str| {
        let shown = show(&daemon, github, subject).unwrap();
        shown.pull_request.unwrap().merges
    };
    listed(&daemon, 0);
    let github = GitHub::with(Vec::new());
    for (more, expected) in [
        (
            json!({"state": "OPEN", "mergeable": "MERGEABLE"}),
            Some(Merges::Cleanly),
        ),
        (
            json!({"state": "OPEN", "mergeable": "CONFLICTING"}),
            Some(Merges::WithConflicts),
        ),
        (
            json!({"state": "OPEN", "mergeable": "UNKNOWN"}),
            Some(Merges::Unknown),
        ),
        (
            json!({"state": "MERGED", "mergeable": "MERGEABLE", "mergedAt": stamp(10)}),
            None,
        ),
    ] {
        list_as(more);
        assert_eq!(merges(&github, "#7"), expected);
        assert_eq!(merges(&github, "fix/login"), expected);
    }
    assert!(github.asked().is_empty());

    // The listing is a while old, and GitHub knows better, or not yet.
    for (now, expected) in [
        ("CONFLICTING", Merges::WithConflicts),
        ("UNKNOWN", Merges::Cleanly),
    ] {
        let daemon = Daemon::new();
        listed(&daemon, 2 * LISTED_FOR_MS);
        list(
            &daemon.work,
            &daemon.repository(),
            vec![pull_request(
                7,
                "me",
                "fix/login",
                json!({"state": "OPEN", "mergeable": "MERGEABLE"}),
            )],
        );
        let current = json!({"state": "OPEN", "mergeable": now});
        let github = GitHub::with(vec![printed(7, "me", "fix/login", current)]);
        let shown = show(&daemon, &github, "#7").unwrap();
        assert_eq!(shown.pull_request.unwrap().merges, Some(expected), "{now}");
        assert_eq!(github.asked(), ["me/repo#7"]);
    }
}

/// What it said of the pull request alone can be from long before the listing.
#[test]
fn the_newer_answer_is_shown_while_github_is_failing() {
    let reviewed = |mergeable, decision| {
        let state = json!({"state": "OPEN", "mergeable": mergeable, "reviewDecision": decision});
        printed(7, "me", "fix/login", state)
    };
    for (asked_ago, expected) in [
        (
            LISTED_FOR_MS + 1000,
            (Merges::WithConflicts, Review::ChangesRequested),
        ),
        (10 * LISTED_FOR_MS, (Merges::Cleanly, Review::Approved)),
    ] {
        let daemon = Daemon::new();
        listed(&daemon, 2 * LISTED_FOR_MS);
        let on_board = serde_json::from_value(reviewed("MERGEABLE", "APPROVED")).unwrap();
        list(&daemon.work, &daemon.repository(), vec![on_board]);
        let github = GitHub::with(vec![reviewed("CONFLICTING", "CHANGES_REQUESTED")]);
        show(&daemon, &github, "#7").unwrap();
        assert_eq!(github.asked(), ["me/repo#7"]);

        daemon
            .work
            .age_observations(Duration::from_millis(asked_ago));
        let down = Arc::new(GitHub {
            down: true,
            ..GitHub::default()
        });
        let shown = show(&daemon, &down, "#7").unwrap();
        assert_eq!(down.asked(), ["me/repo#7"]);
        let pull_request = shown.pull_request.unwrap();
        let said = pull_request.merges.zip(pull_request.review);
        assert_eq!(said, Some(expected), "asked {asked_ago} ms ago");
        // Either way GitHub could not say what it is now.
        assert!(shown.forge_error.is_some());
    }
}

#[test]
fn a_holder_is_known_without_github() {
    let mut daemon = Daemon::new();
    listed(&daemon, 2 * LISTED_FOR_MS);
    let maker = daemon.open(Provider::Claude, FIRST);
    append(
        &daemon.claude(FIRST),
        &(pushed(1) + &ran(2, &daemon.login(), "gh pr edit 8 --title Later", "")),
    );
    daemon.turn(maker);
    let github = Arc::new(GitHub {
        down: true,
        ..GitHub::default()
    });
    // As it was last listed, and one that was never listed.
    for (subject, known) in [("#7", Some(PullRequestState::Open)), ("#8", None)] {
        let shown = show(&daemon, &github, subject).unwrap();
        assert_eq!(state(&shown), known, "{subject}");
        assert!(
            shown
                .forge_error
                .as_ref()
                .is_some_and(|error| error.contains("error connecting")),
            "{subject}: {shown:?}"
        );
        let worked = shown.holder.iter().chain(&shown.others).next();
        assert_eq!(worked.map(|worked| worked.session), Some(maker));
    }
    // It isn't asked again at once.
    assert_eq!(github.asked(), ["me/repo#7"]);
}

/// Its address is unknown until GitHub was read, and with it part of what was
/// done to it, so who is found is not said to be everyone.
#[test]
fn a_project_github_never_answered_for_says_so() {
    let mut daemon = Daemon::new();
    let maker = daemon.open(Provider::Claude, FIRST);
    append(
        &daemon.claude(FIRST),
        &ran(2, &daemon.login(), "gh pr edit 7 --title Later", ""),
    );
    daemon.turn(maker);
    {
        let mut shared = daemon.work.shared();
        let tracked = shared.projects.get_mut(&daemon.repository()).unwrap();
        tracked.snapshot = None;
        tracked.forge = Forge::Unavailable {
            reason: "not signed in".to_owned(),
        };
    }
    let github = GitHub::with(Vec::new());
    let shown = show(&daemon, &github, "#7").unwrap();
    assert_eq!(shown.pull_request, Some(PullRequest::numbered(7)));
    assert_eq!(shown.forge_error.as_deref(), Some("not signed in"));
    let worked = shown.holder.iter().chain(&shown.others).next();
    assert_eq!(worked.map(|worked| worked.session), Some(maker));
    assert!(github.asked().is_empty());
}

#[test]
fn a_merged_pull_request_is_not_held_by_who_uses_its_branch_now() {
    let mut daemon = Daemon::new();
    let merged = json!({"state": "MERGED", "mergedAt": stamp(10)});
    list(
        &daemon.work,
        &daemon.repository(),
        vec![
            unmerged(7, "me", "fix/login"),
            pull_request(3, "me", "fix/login", merged),
        ],
    );
    listed(&daemon, 0);
    let earlier = daemon.open(Provider::Claude, FIRST);
    append(&daemon.claude(FIRST), &pushed(9));
    daemon.turn(earlier);
    let now = daemon.open(Provider::Claude, SECOND);
    append(&daemon.claude(SECOND), &pushed(11));
    daemon.turn(now);
    let github = GitHub::with(Vec::new());
    for (subject, holder) in [("#3", earlier), ("#7", now), ("fix/login", now)] {
        let shown = show(&daemon, &github, subject).unwrap();
        assert_eq!(shown.holder.unwrap().session, holder, "{subject}");
        assert!(shown.others.is_empty(), "{subject}");
    }
    assert!(github.asked().is_empty());
}

/// Who had last worked on a branch when its pull request merged, though
/// someone who had worked on it before then has used it for another since.
#[test]
fn work_on_a_reused_branch_counts_for_the_pull_request_it_was_for() {
    let mut daemon = Daemon::new();
    let merged = json!({"state": "MERGED", "mergedAt": stamp(10)});
    list(
        &daemon.work,
        &daemon.repository(),
        vec![
            unmerged(7, "me", "fix/login"),
            pull_request(3, "me", "fix/login", merged),
        ],
    );
    listed(&daemon, 0);
    let again = daemon.open(Provider::Claude, FIRST);
    append(&daemon.claude(FIRST), &(pushed(1) + &pushed(12)));
    daemon.turn(again);
    let last = daemon.open(Provider::Claude, SECOND);
    append(&daemon.claude(SECOND), &pushed(9));
    daemon.turn(last);
    let github = GitHub::with(Vec::new());
    let shown = show(&daemon, &github, "#3").unwrap();
    assert_eq!(shown.holder.unwrap().session, last);
    let times = |work: &crate::work::holders::Contributor| {
        (work.session, work.first_at_unix_ms, work.last_at_unix_ms)
    };
    assert_eq!(
        shown.others.iter().map(times).collect::<Vec<_>>(),
        [(again, at(1), at(1))]
    );
    let shown = show(&daemon, &github, "#7").unwrap();
    assert_eq!(times(&shown.holder.unwrap()), (again, at(12), at(12)));
    assert!(shown.others.is_empty());
}

#[test]
fn a_pull_request_of_another_repository_is_shown_without_a_project() {
    let mut daemon = Daemon::new();
    let maker = daemon.open(Provider::Claude, FIRST);
    append(
        &daemon.claude(FIRST),
        &ran(
            1,
            &daemon.root.join("app"),
            "git -C ../elsewhere push",
            &sent("fork", "patch"),
        ),
    );
    daemon.turn(maker);
    let theirs = json!({"state": "OPEN", "url": "https://github.com/them/repo/pull/3"});
    let github = GitHub::with(vec![printed(3, "fork", "patch", theirs)]);
    let shown = show(&daemon, &github, "them/repo#3").unwrap();
    assert_eq!(shown.project, None);
    assert_eq!(shown.branch.as_deref(), Some("patch"));
    assert_eq!(state(&shown), Some(PullRequestState::Open));
    assert_eq!(shown.holder.unwrap().session, maker);
}

#[test]
fn a_branch_without_a_card_is_shown_when_someone_worked_on_it() {
    let mut daemon = Daemon::new();
    let github = GitHub::with(Vec::new());
    let unknown = show(&daemon, &github, "fix/logout").unwrap_err();
    assert_eq!(unknown, "No card on the board is named fix/logout");
    let maker = daemon.open(Provider::Claude, FIRST);
    append(
        &daemon.claude(FIRST),
        &ran(1, Path::new("/gone"), "git push", &sent("me", "fix/logout")),
    );
    daemon.turn(maker);
    let shown = show(&daemon, &github, "fix/logout").unwrap();
    assert_eq!(shown.branch.as_deref(), Some("fix/logout"));
    assert_eq!((shown.column, shown.pull_request), (None, None));
    assert_eq!(shown.holder.unwrap().session, maker);
}

#[test]
fn a_pull_request_that_does_not_exist_is_not_shown() {
    let daemon = Daemon::new();
    let github = GitHub::with(Vec::new());
    for (subject, said) in [
        (
            "#99",
            "GitHub shows no pull request #99 in me/repo, which may be mistyped, renamed or private",
        ),
        (
            "them/repo#99",
            "GitHub shows no pull request #99 in them/repo, which may be mistyped, renamed or private",
        ),
    ] {
        assert_eq!(show(&daemon, &github, subject).unwrap_err(), said);
    }
    // It may be opened, or its repository made visible, at any time, so
    // it is asked about again when someone names it a minute later.
    let asked = github.asked().len();
    show(&daemon, &github, "#99").unwrap_err();
    assert_eq!(github.asked().len(), asked);
    daemon.work.age_observations(Duration::from_secs(61));
    show(&daemon, &github, "#99").unwrap_err();
    assert_eq!(github.asked().len(), asked + 1);
}

/// An agent that has only begun is there before anything it did is.
#[test]
fn an_agent_in_the_worktree_is_named_before_it_did_anything() {
    let mut daemon = Daemon::new();
    listed(&daemon, 0);
    let beginner = daemon.open_in(Provider::Claude, FIRST, &daemon.login());
    let github = GitHub::with(Vec::new());
    let shown = show(&daemon, &github, "#7").unwrap();
    assert_eq!((&shown.holder, shown.others.len()), (&None, 0));
    let present = shown
        .present
        .iter()
        .map(|occupant| (occupant.session, occupant.provider))
        .collect::<Vec<_>>();
    assert_eq!(present, [(beginner, Some(Provider::Claude))]);
    append(&daemon.claude_in(&daemon.login(), FIRST), &pushed(1));
    daemon.turn(beginner);
    let shown = show(&daemon, &github, "#7").unwrap();
    assert_eq!(shown.holder.unwrap().session, beginner);
    assert_eq!(shown.present, []);
}

/// Agents ask often, and nobody watches a board because they do.
#[test]
fn asking_about_one_pull_request_does_not_have_github_polled() {
    let daemon = Daemon::new();
    listed(&daemon, 0);
    daemon
        .work
        .shared()
        .projects
        .get_mut(&daemon.repository())
        .unwrap()
        .last_poll = Instant::now().checked_sub(Duration::from_secs(3600));
    let github = GitHub::with(Vec::new());
    for subject in ["#7", "fix/login"] {
        show(&daemon, &github, subject).unwrap();
    }
    let shared = daemon.work.shared();
    assert!(!shared.projects[&daemon.repository()].poll_requested);
}

#[test]
fn a_number_alone_needs_to_be_asked_for_in_one_project() {
    let daemon = Daemon::new();
    listed(&daemon, 0);
    let registry = daemon.host.services().execution_registry().unwrap();
    registry
        .lock()
        .unwrap()
        .apply(&ModelEdit::OpenProject {
            repository: daemon.root.join("other/.git"),
            name: "other".into(),
            kind: ProjectKind::Git,
        })
        .unwrap();
    let github = GitHub::with(Vec::new());
    let refused = show(&daemon, &github, "#7").unwrap_err();
    assert!(refused.contains("--project"), "{refused}");
    let shown = show(&daemon, &github, "me/repo#7").unwrap();
    assert_eq!(shown.project.unwrap().name, "app");
}

#[test]
fn a_session_that_asks_is_told_which_one_it_is() {
    use crate::{
        agent_execution::{Authority, HostedSession},
        control::ControlClient,
        host::client,
    };
    use std::{os::unix::net::UnixStream, thread};

    let mut daemon = Daemon::new();
    listed(&daemon, 0);
    let session = daemon.open(Provider::Claude, FIRST);
    append(&daemon.claude(FIRST), &pushed(1));
    daemon.turn(session);
    let hosted = daemon.host.chat_presentation().session(session).unwrap();
    let registry = daemon.host.services().execution_registry().unwrap();
    let its_own = registry
        .lock()
        .unwrap()
        .register_agent_authority(&HostedSession::Chat(hosted))
        .unwrap();

    let (stream, peer) = UnixStream::pair().unwrap();
    let host = Arc::clone(&daemon.host);
    let server = thread::spawn(move || client::serve_fixture_user(peer, 9, host));
    let mut client = ControlClient::from_stream(stream).unwrap();
    let mut ask = |authority, subject| {
        let asked = Asked {
            scope: Scope::All,
            subject: Subject::parse(subject),
        };
        client.work_show(authority, asked, Duration::from_secs(10))
    };
    let shown = ask(its_own, "#7").unwrap().unwrap();
    let holder = shown.holder.unwrap();
    assert_eq!(
        (holder.session, shown.asker),
        (session, Some(holder.lineage))
    );
    let shown = ask(Authority::default(), "#7").unwrap().unwrap();
    assert_eq!((shown.holder, shown.asker), (Some(holder), None));
    let error = ask(Authority::default(), "fix/logout").unwrap_err();
    assert!(error.to_string().contains("fix/logout"), "{error}");
    drop(client);
    server.join().unwrap();
}

#[test]
fn a_deleted_fork_pull_request_does_not_match_a_local_branch_of_the_same_name() {
    let mut daemon = Daemon::new();
    let deleted_fork = pull_request(
        8,
        "them",
        "fix-tests",
        json!({
            "state": "OPEN",
            "headRepository": null,
        }),
    );
    assert_eq!(deleted_fork.head_repository_key(), None);
    list(&daemon.work, &daemon.repository(), vec![deleted_fork]);
    listed(&daemon, 0);

    let local = daemon.open(Provider::Claude, FIRST);
    let app = daemon.root.join("app");
    append(
        &daemon.claude(FIRST),
        &(ran(1, &app, "git push -q origin fix-tests", "")
            + &ran(1, &app, "git push", &sent("me", "fix-tests"))),
    );
    daemon.turn(local);

    let github = GitHub::with(Vec::new());
    let shown = show(&daemon, &github, "#8").unwrap();
    assert_eq!(shown.pull_request.as_ref().map(|pr| pr.number), Some(8));
    assert_eq!(shown.holder, None);
    assert!(shown.others.is_empty());
    assert!(
        daemon
            .work
            .held(&daemon.host, &Scope::All)
            .unwrap()
            .cards
            .is_empty()
    );

    let explicit = daemon.open(Provider::Claude, SECOND);
    append(
        &daemon.claude(SECOND),
        &ran(
            2,
            &app,
            "gh pr create --fill",
            "https://github.com/me/repo/pull/8\n",
        ),
    );
    daemon.turn(explicit);

    let shown = show(&daemon, &github, "#8").unwrap();
    assert_eq!(
        shown.holder.as_ref().map(|holder| holder.session),
        Some(explicit)
    );
    assert!(shown.others.is_empty());
    let held = daemon.work.held(&daemon.host, &Scope::All).unwrap();
    assert_eq!(
        held.of(
            &daemon.repository(),
            &ItemKey::Branch("fix-tests".to_owned()),
        )
        .map(|holder| holder.session),
        Some(explicit)
    );
}

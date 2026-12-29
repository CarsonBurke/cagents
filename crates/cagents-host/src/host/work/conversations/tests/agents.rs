//! What a conversation's list says of the agents it started.

use super::*;
use crate::host::work::store::Touch;

/// #2, whose branch is `old`, merged then.
const MERGED_AT: u64 = 1_795_478_400_000;
const PROJECT: &str = "/w/app/.git";

fn merged(number: u64, branch: &str) -> crate::github::PullRequest {
    let mut merged = listed(number, branch, "MERGED");
    merged.merged_at = Some("2026-11-24T00:00:00Z".to_owned());
    merged.closed_at = merged.merged_at.clone();
    merged
}

/// The project of [`facts`], whose board lists `pull_requests` and whose
/// default branch is `main`.
fn listing(pull_requests: Vec<crate::github::PullRequest>) -> Facts {
    let mut facts = facts("/w/app");
    let project = facts.project.as_mut().unwrap();
    let mut snapshot = (**project.snapshot.as_ref().unwrap()).clone();
    snapshot.pull_requests = pull_requests;
    project.snapshot = Some(Arc::new(snapshot));
    let mut local = (**project.local.as_ref().unwrap()).clone();
    local.base = Some(super::super::super::scan::Base {
        refname: "refs/remotes/origin/main".to_owned(),
        oid: "abc".to_owned(),
    });
    project.local = Some(Arc::new(local));
    facts
}

/// What the agents made: what it was, how and when.
fn team<const N: usize>(made: [(&str, Relation, u64); N]) -> team::Team {
    let made = made.map(|(target, relation, at_unix_ms)| Touch {
        target: target.to_owned(),
        relation,
        at_unix_ms,
        by_subagent: false,
    });
    team::Team::of(made.to_vec(), Some(PROJECT), 1)
}

fn assembled(
    watched: &Watched,
    facts: &Facts,
    observed: &BTreeMap<PullRequestKeyOrd, Observed>,
    branches: &BTreeMap<(RepoKeyOrd, String), BranchLookup>,
) -> ConversationPullRequests {
    assemble(
        watched,
        Some(facts),
        observed,
        branches,
        None,
        &BTreeMap::new(),
        &bases::Heads::default(),
    )
}

#[test]
fn what_agents_did_is_listed_with_the_pull_request_it_was_for() {
    let facts = listing(vec![
        listed(1, "feat", "OPEN"),
        merged(2, "old"),
        listed(3, "own", "OPEN"),
        // The name used again, and one merging the default branch elsewhere.
        listed(5, "old", "OPEN"),
        listed(6, "main", "OPEN"),
    ]);
    let team = team([
        ("github.com/me/repo#1", Relation::Created, 10),
        ("github.com/me/repo:feat", Relation::Pushed, 20),
        ("/w/app/.git:feat", Relation::Edited, 15),
        ("github.com/me/repo:old", Relation::Pushed, MERGED_AT - 1),
        ("/w/app/.git:old", Relation::Edited, MERGED_AT + 1),
        // Everyone's, and other projects'.
        ("github.com/me/repo:main", Relation::Pushed, 30),
        ("/w/app/.git:main", Relation::Edited, 30),
        ("github.com/me/other:feat", Relation::Pushed, 30),
        ("/w/other/.git:feat", Relation::Edited, 30),
        ("/w/other/.git#3", Relation::Pushed, 30),
    ]);
    let (made, waiting) = team.pull_requests(&facts, &BTreeMap::new(), &BTreeMap::new());
    assert!(!waiting);
    assert_eq!(
        made.into_iter()
            .map(|(key, made)| (key.number, made.relation))
            .collect::<Vec<_>>(),
        [
            (1, Relation::Created),
            (2, Relation::Pushed),
            (5, Relation::Edited),
        ]
    );

    // It is the conversation's work too, though it only named it. Of what was
    // worked on alike, its own is first.
    let mut watched = watched(&[
        (Reference::Number(1), Relation::Mentioned, false),
        (branch(None, "own"), Relation::Pushed, false),
    ]);
    watched.team = Some(team);
    assert_eq!(
        rows(&assembled(
            &watched,
            &facts,
            &BTreeMap::new(),
            &BTreeMap::new()
        )),
        [
            (1, Relation::Created, false, true),
            (3, Relation::Pushed, false, false),
            (2, Relation::Pushed, false, true),
            (5, Relation::Edited, false, true),
            // Its own, as the conversation works on `main`.
            (6, Relation::CheckedOut, true, false),
        ]
    );
}

/// The board lists only the latest, so of a name used again it can have the
/// new pull request without the old.
#[test]
fn an_agents_push_stays_with_a_merged_pull_request_the_board_no_longer_lists() {
    let team = team([("github.com/me/repo:old", Relation::Pushed, MERGED_AT - 1)]);
    let looked_up = BTreeMap::from([(key("me", 2), observed_now(&merged(2, "old"), 1, None))]);
    let made = |board, observed| {
        let (made, waiting) = team.pull_requests(&listing(board), observed, &BTreeMap::new());
        let numbers = made.into_keys().map(|key| key.number).collect::<Vec<_>>();
        (numbers, waiting)
    };
    let again = || vec![listed(5, "old", "OPEN")];
    let nothing = BTreeMap::new();
    assert_eq!(made(again(), &nothing), (vec![5], false));
    assert_eq!(made(again(), &looked_up), (vec![2], false));
    // It is known by its number before GitHub says what the branch heads.
    assert_eq!(made(Vec::new(), &looked_up), (vec![2], true));
    // A fork's branch of that name is not the project's.
    let mut fork = merged(2, "old");
    fork.head_repository_owner.as_mut().unwrap().login = "ada".to_owned();
    let looked_up = BTreeMap::from([(key("me", 2), observed_now(&fork, 1, None))]);
    assert_eq!(made(again(), &looked_up), (vec![5], false));
    // One last read while it was open can have finished before the push.
    let open = listed(2, "old", "OPEN");
    let looked_up = BTreeMap::from([(key("me", 2), observed_now(&open, 1, None))]);
    assert_eq!(made(again(), &looked_up), (vec![5], false));
}

#[test]
fn an_agents_pull_request_is_listed_before_github_says_what_it_is() {
    let facts = Arc::new(listing(Vec::new()));
    // It named #31 too, by a number that could as well be an issue's.
    let mut watched = watched(&[
        (Reference::Number(31), Relation::Mentioned, false),
        (Reference::Number(40), Relation::Mentioned, false),
    ]);
    watched.caught_up = true;
    watched.located_id = Some("conversation".to_owned());
    watched.coverage = TranscriptCoverage::Complete;
    watched.watchers = BTreeMap::from([(1, Weak::new())]);
    watched.team = Some(team([
        ("github.com/me/repo#30", Relation::Created, 10),
        ("github.com/me/repo#31", Relation::Created, 10),
        ("github.com/me/repo:old", Relation::Pushed, MERGED_AT - 1),
    ]));
    watched.facts = Some((0, Some(facts.clone())));
    let conversation = TerminalId::new();
    let mut state = State::default();
    state.watched.insert(conversation, watched);
    let asked = |state: &State| {
        let facts = BTreeMap::from([(conversation, Some(facts.clone()))]);
        state.due_lookups(&[conversation], &facts).0
    };
    let list = |state: &State| {
        let watched = &state.watched[&conversation];
        assembled(watched, &facts, &state.observed, &state.branches)
    };
    let base = RepoKeyOrd::from(&repo("me"));
    let old = Lookup::Branch {
        base: base.clone(),
        head: base.clone(),
        branch: "old".to_owned(),
    };
    let number = |number| Lookup::PullRequest(key("me", number));
    // What the conversation itself named comes first, though it only named it.
    // Until something is known of an agent's, it is asked about in the fewest
    // requests, as one only named is.
    let first = [
        (Relation::Mentioned, number(40)),
        (Relation::Mentioned, number(31)),
        (Relation::Pushed, old),
        (Relation::Mentioned, number(30)),
    ];
    assert!(asked(&state) == first);
    // A window may know what they are from before.
    let unread = list(&state);
    assert_eq!(
        rows(&unread),
        [
            (31, Relation::Created, false, true),
            (30, Relation::Created, false, true),
        ]
    );
    assert!(
        unread
            .pull_requests
            .iter()
            .all(|row| row.pull_request.is_none())
    );
    // The list says when GitHub doesn't answer for one.
    assert_eq!(unread.forge_error, None);
    unanswered(&mut state, key("me", 30));
    assert_eq!(list(&state).forge_error.as_deref(), Some(UNANSWERED));

    // GitHub describes #30 and the branch's #2, and knows neither other.
    let answered = now_unix_ms();
    for found in [listed(30, "new", "OPEN"), merged(2, "old")] {
        state.observed.insert(
            key("me", found.number),
            observed_now(&found, answered, None),
        );
    }
    for number in [31, 40] {
        let nothing = Observed {
            missing: true,
            checked: Some(Instant::now()),
            ..Observed::default()
        };
        state.observed.insert(key("me", number), nothing);
    }
    state.branches.insert(
        (base, "old".to_owned()),
        BranchLookup {
            number: Some(2),
            checked: Instant::now(),
            failures: 0,
        },
    );
    state.prune_caches();
    assert!(asked(&state).is_empty());
    let read = list(&state);
    assert_eq!(read.forge_error, None);
    assert_eq!(
        rows(&read),
        [
            (30, Relation::Created, false, true),
            (2, Relation::Pushed, false, true),
        ]
    );
    // An open one is read again as one that is worked on is, with its checks.
    let read = state.observed.get_mut(&key("me", 30)).unwrap();
    read.checked = Instant::now().checked_sub(OPEN_FOR);
    assert!(asked(&state) == [(Relation::Created, number(30))]);
}

#[test]
fn a_chat_lists_what_its_agents_work_on_as_they_do() {
    use super::super::super::holders::tests::{
        Daemon, FIRST, SECOND, append, list, pushed, ran, unmerged,
    };
    let mut daemon = Daemon::new();
    let lead = daemon.open(Provider::Claude, FIRST);
    let agent = daemon.open(Provider::Claude, SECOND);
    let delivery = Arc::new(DeliveryQueue::new(1, 16));
    daemon
        .work
        .watch_conversation(&daemon.host, 1, lead, Arc::downgrade(&delivery))
        .unwrap();
    let listed = |daemon: &Daemon| {
        daemon
            .work
            .conversation_pass(&daemon.host, &mut files::Watches::new(|| {}));
        rows(
            daemon.work.conversations().watched[&lead]
                .sent
                .as_ref()
                .unwrap(),
        )
    };
    append(&daemon.claude(SECOND), &pushed(1));
    daemon.turn(agent);
    // Until the lead started it, it is another chat of the project's.
    assert_eq!(listed(&daemon), []);

    daemon.started_by(lead, agent);
    append(
        &daemon.claude(SECOND),
        &ran(
            2,
            &daemon.login(),
            "gh pr create --fill",
            "https://github.com/me/repo/pull/9\n",
        ),
    );
    daemon.later_turn(agent);
    list(
        &daemon.work,
        &daemon.repository(),
        vec![unmerged(7, "me", "fix/login"), unmerged(9, "me", "other")],
    );
    assert_eq!(
        listed(&daemon),
        [
            (9, Relation::Created, false, true),
            (7, Relation::Pushed, false, true),
        ]
    );
}

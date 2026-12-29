use super::*;
use crate::work::{CheckState, PullRequest, PullRequestState, Relation};

#[test]
fn work_watch_waits_longer_only_after_a_refusal_the_daemon_will_repeat() {
    use crate::{control::ControlError, terminal::ipc::ProtocolErrorCode};

    let pending = ControlError::Remote {
        code: ProtocolErrorCode::TerminalUnavailable,
        message: "The conversation is not hosted yet".into(),
        retryable: true,
    };
    let unknown = ControlError::Remote {
        code: ProtocolErrorCode::InvalidRequest,
        message: "No such conversation".into(),
        retryable: false,
    };
    assert_eq!(refusal_delay(&pending), None);
    assert_eq!(refusal_delay(&unknown), Some(Duration::from_secs(30)));
}

fn repo(owner: &str) -> GitHubRepoKey {
    GitHubRepoKey::new("github.com", None, owner, "repo").unwrap()
}

fn row(number: u64, relation: Relation) -> ConversationPullRequest {
    ConversationPullRequest {
        repository: repo("me"),
        number,
        relation,
        by_subagent: false,
        current_branch: false,
        pull_request: Some(PullRequest {
            number,
            title: format!("Change {number}"),
            url: format!("https://github.com/me/repo/pull/{number}"),
            state: PullRequestState::Open,
            draft: false,
            head_oid: String::new(),
            contains_local_head: true,
            checks: None,
            review: None,
            updated_at: String::new(),
            read: Some(crate::work::Read::new("reader", 0)),
            size: None,
            created_at: None,
            mergeable: None,
        }),
        observed_at_unix_ms: None,
        diff: None,
        checks: Vec::new(),
        changed_files: None,
    }
}

fn listed(
    conversation: TerminalId,
    revision: u64,
    rows: Vec<ConversationPullRequest>,
    first: bool,
) -> Watch {
    Watch::Listed {
        conversation,
        revision,
        list: Arc::new(ConversationPullRequests {
            issues: Vec::new(),
            generated_at_unix_ms: 0,
            repository: Some(repo("me")),
            pull_requests: rows,
            transcript: TranscriptCoverage::Complete,
            forge_error: None,
            worktrees: Vec::new(),
        }),
        first,
    }
}

/// A list from a daemon that says `error` of reading GitHub.
fn listed_while(
    error: Option<&str>,
    conversation: TerminalId,
    revision: u64,
    rows: Vec<ConversationPullRequest>,
) -> Watch {
    let mut watch = listed(conversation, revision, rows, revision == 1);
    let Watch::Listed { list, .. } = &mut watch else {
        unreachable!()
    };
    Arc::make_mut(list).forge_error = error.map(str::to_owned);
    watch
}

fn check(name: &str, state: CheckState) -> Check {
    Check {
        name: name.to_owned(),
        workflow: String::new(),
        state,
        url: format!("https://github.com/me/repo/actions/{name}"),
    }
}

#[test]
fn lists_follow_the_inspected_conversation_and_its_revisions() {
    let mut state = State::default();
    let conversation = TerminalId::new();
    assert!(state.retarget(Some(conversation)));
    // Retargeting to the conversation it already follows keeps it.
    assert!(!state.retarget(Some(conversation)));
    state.update(
        listed(conversation, 2, vec![row(1, Relation::Created)], true),
        &Observations::default(),
    );
    assert_eq!(state.rows().len(), 1);
    // An older revision on the same connection is not newer.
    state.update(
        listed(conversation, 1, Vec::new(), false),
        &Observations::default(),
    );
    assert_eq!(state.rows().len(), 1);
    // A reconnection starts its revisions again.
    state.update(
        listed(
            conversation,
            1,
            vec![row(1, Relation::Created), row(2, Relation::Mentioned)],
            true,
        ),
        &Observations::default(),
    );
    assert_eq!(state.work().len(), 1);
    assert!(state.mentioned(false).is_empty(), "unless the settings ask");
    assert_eq!(state.mentioned(true).len(), 1);
    assert!(state.lists_work());
    // Another conversation's list is not this one's.
    state.update(
        listed(TerminalId::new(), 9, Vec::new(), true),
        &Observations::default(),
    );
    assert_eq!(state.rows().len(), 2);
    // The next conversation's list is read afresh.
    assert!(state.retarget(Some(TerminalId::new())));
    assert!(state.rows().is_empty());
    assert!(!state.lists_work());
    assert!(state.retarget(None));
    assert!(state.conversation.is_none());
    assert!(!state.lists_work());
}

/// How far back a long chat was looked through is not the reader's concern;
/// that it couldn't be read at all is.
#[test]
fn only_a_chat_that_cannot_be_read_says_so() {
    for coverage in [
        TranscriptCoverage::Partial,
        TranscriptCoverage::Empty { partial: true },
    ] {
        assert_eq!(coverage_note(&coverage), None);
    }
    let reason = "This chat's transcript could not be found.".to_owned();
    assert_eq!(
        coverage_note(&TranscriptCoverage::Unavailable {
            reason: reason.clone()
        }),
        Some(reason)
    );
}

#[test]
fn a_lost_watch_keeps_the_list_that_arrived() {
    let conversation = TerminalId::new();
    let mut state = State::default();
    state.retarget(Some(conversation));
    state.update(
        listed(conversation, 1, vec![row(4, Relation::Created)], true),
        &Observations::default(),
    );
    state.update(
        Watch::Lost {
            conversation,
            error: "refused".to_owned(),
        },
        &Observations::default(),
    );
    assert!(state.lists_work(), "what arrived stays what was true");
}

#[test]
fn a_fresh_unread_list_keeps_the_work_already_listed() {
    let conversation = TerminalId::new();
    let mut state = State::default();
    state.retarget(Some(conversation));
    state.update(
        listed(conversation, 5, vec![row(4, Relation::Created)], true),
        &Observations::default(),
    );
    assert!(state.lists_work());
    // A restarted daemon lists the conversation afresh before reading
    // its transcript again, and knows sooner what its agents did.
    let agents = ConversationPullRequest {
        by_subagent: true,
        ..row(5, Relation::Created)
    };
    for (revision, rows) in [(1, Vec::new()), (2, vec![agents])] {
        let mut unread = listed(conversation, revision, rows, revision == 1);
        let Watch::Listed { list, .. } = &mut unread else {
            unreachable!()
        };
        Arc::make_mut(list).transcript = TranscriptCoverage::Pending;
        state.update(unread, &Observations::default());
        assert_eq!(
            state.rows(),
            [row(4, Relation::Created)],
            "the work it listed stays"
        );
    }
    // The read that follows is what replaces it, even when it finds none.
    state.update(
        listed(conversation, 3, Vec::new(), false),
        &Observations::default(),
    );
    assert!(!state.lists_work());
}

/// A daemon that has just started, or can't reach GitHub, lists pull requests
/// without saying what they are.
#[test]
fn rows_the_daemon_cannot_describe_keep_what_was_known_of_them() {
    let conversation = TerminalId::new();
    let unread = |number| ConversationPullRequest {
        pull_request: None,
        ..row(number, Relation::Created)
    };
    let mut known = row(4, Relation::Created);
    known.checks = vec![
        check("lint", CheckState::Passed),
        check("test", CheckState::Passed),
    ];
    let mut state = State::default();
    state.retarget(Some(conversation));
    show(
        &mut state,
        listed(conversation, 1, vec![known.clone()], true),
    );
    show(
        &mut state,
        listed(conversation, 1, vec![unread(4), unread(5)], true),
    );
    assert_eq!(state.rows(), [known.clone(), unread(5)]);

    // What was remembered from before a restart fills in the rest, and only
    // the daemon says what the conversation did.
    let Watch::Listed {
        list: remembered, ..
    } = listed(conversation, 1, vec![row(5, Relation::Mentioned)], true)
    else {
        unreachable!()
    };
    state.recall(&remembered, &Observations::default());
    assert_eq!(state.rows(), [known, row(5, Relation::Created)]);
}

/// A chat's agents can have worked on hundreds of pull requests, so none of
/// them shows as a number alone while GitHub is about to say what it is.
#[test]
fn an_agents_pull_request_shows_once_github_has_described_it() {
    let conversation = TerminalId::new();
    let described = ConversationPullRequest {
        by_subagent: true,
        ..row(5, Relation::Created)
    };
    let agents = ConversationPullRequest {
        pull_request: None,
        ..described.clone()
    };
    let own = ConversationPullRequest {
        pull_request: None,
        ..row(4, Relation::Created)
    };
    let list = |revision, rows, error| listed_while(error, conversation, revision, rows);
    let mut state = State::default();
    state.retarget(Some(conversation));
    show(&mut state, list(1, vec![agents.clone()], None));
    assert!(!state.lists_work());
    assert_eq!(state.run_work(), None, "unread is not the same as none");
    let mentioned = row(3, Relation::Mentioned);
    show(&mut state, list(2, vec![agents.clone(), mentioned], None));
    assert_eq!(state.run_work(), None, "nor is having only named others");
    show(&mut state, list(3, vec![own.clone(), agents.clone()], None));
    assert_eq!(rows_of(&state), ["#4"]);
    show(
        &mut state,
        list(4, vec![own.clone(), agents.clone()], Some("rate limited")),
    );
    assert_eq!(rows_of(&state), ["#4", "#5"]);
    // GitHub can be read again but has yet to describe them: the one shown
    // stays, and one not shown waits.
    let another = ConversationPullRequest {
        number: 6,
        ..agents.clone()
    };
    for revision in [5, 6] {
        let rows = vec![own.clone(), agents.clone(), another.clone()];
        show(&mut state, list(revision, rows, None));
        assert_eq!(rows_of(&state), ["#4", "#5"]);
    }
    show(&mut state, list(7, vec![own, described], None));
    assert_eq!(rows_of(&state), ["#4", "#5"]);
}

/// A run's page keeps them too, though it gives no row a place of its own.
#[test]
fn a_run_page_keeps_an_agents_pull_request_shown_by_its_number() {
    let conversation = TerminalId::new();
    let agents = ConversationPullRequest {
        by_subagent: true,
        pull_request: None,
        ..row(5, Relation::Created)
    };
    let mut state = State::default();
    state.retarget(Some(conversation));
    for (revision, error) in [(1, Some("rate limited")), (2, None), (3, None)] {
        let watch = listed_while(error, conversation, revision, vec![agents.clone()]);
        state.update(watch, &Observations::default());
        let work = state.run_work().expect("the page has it to show");
        assert_eq!(work.items.len(), 1, "list {revision}");
    }
}

fn worktree(path: &str, pull_request: Option<u64>) -> ConversationWorktree {
    ConversationWorktree {
        path: PathBuf::from(path),
        branch: Some(path.trim_start_matches('/').to_owned()),
        by_subagent: false,
        changed_paths: Some(1),
        diff: None,
        pull_request,
        last_activity_unix_ms: None,
        head_comparison: None,
    }
}

/// A list with `worktrees` beside its `rows`.
fn with_worktrees(
    conversation: TerminalId,
    revision: u64,
    rows: Vec<ConversationPullRequest>,
    worktrees: Vec<ConversationWorktree>,
) -> Watch {
    let Watch::Listed {
        list, conversation, ..
    } = listed(conversation, revision, rows, revision == 1)
    else {
        unreachable!()
    };
    Watch::Listed {
        conversation,
        revision,
        list: Arc::new(ConversationPullRequests {
            issues: Vec::new(),
            worktrees,
            ..(*list).clone()
        }),
        first: revision == 1,
    }
}

/// `watch` arriving and its rows placed, with Projects listing every
/// worktree.
fn show(state: &mut State, watch: Watch) {
    state.update(watch, &Observations::default());
    state.place(&|_| true);
}

/// What a row goes by here: its pull request's number, or its worktree's
/// branch.
fn named(work: &Work<'_>) -> String {
    match work {
        Work::PullRequest { row, .. } => format!("#{}", row.number),
        Work::Worktree(worktree) => worktree_branch(worktree),
    }
}

/// What each Work row is, top to bottom.
fn rows_of(state: &State) -> Vec<String> {
    state.work().iter().map(named).collect()
}

/// The worktree the changes and files show, with the conversation running
/// in `here` and Projects listing what `openable` says.
fn changes_at(
    state: &State,
    choices: &Choices,
    here: Option<&str>,
    openable: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    state
        .changes(choices, &state.work(), here.map(Path::new), openable)
        .map(|worktree| worktree.path.clone())
}

/// The rows go most recently changed first: a worktree by its files and
/// commits, a pull request by its worktree's, or by GitHub's update when
/// it has none here. While an agent edits two worktrees by turns, the
/// rows hold still; a minute after they were sorted, the next list sorts
/// them again.
#[test]
fn rows_go_most_recently_changed_first_and_hold_still_between_sorts() {
    const MINUTE: u64 = 60 * 1000;
    let at = |mut watch: Watch, now: u64| {
        let Watch::Listed { list, .. } = &mut watch else {
            unreachable!()
        };
        Arc::make_mut(list).generated_at_unix_ms = now;
        watch
    };
    let edited = |path: &str, pull_request, changed: u64| ConversationWorktree {
        last_activity_unix_ms: Some(changed),
        head_comparison: None,
        ..worktree(path, pull_request)
    };
    let mut merged = row(35, Relation::Updated);
    // 1970-01-01T00:00:05Z: GitHub's update, for a row with no worktree.
    merged.pull_request.as_mut().unwrap().updated_at = "1970-01-01T00:00:05Z".into();
    let rows = vec![row(41, Relation::Created), merged];
    let mut state = State::default();
    let conversation = TerminalId::new();
    state.retarget(Some(conversation));
    let list = |revision, cache: u64, docs: u64| {
        with_worktrees(
            conversation,
            revision,
            rows.clone(),
            vec![
                edited("/cache", Some(41), cache),
                edited("/docs", None, docs),
            ],
        )
    };
    // The daemon lists pull requests first; the rows go by time. The
    // changes follow the daemon's first worktree, whichever row leads.
    show(&mut state, at(list(1, 1_000, 9_000), 10 * MINUTE));
    assert_eq!(rows_of(&state), ["docs", "#35", "#41"]);

    let choices = Choices::default();
    let followed = |state: &State| changes_at(state, &choices, None, &|_| true);
    assert_eq!(followed(&state), Some(PathBuf::from("/cache")));
    // #41's worktree is edited now, and docs' again: nothing moves
    // within the minute.
    show(
        &mut state,
        at(list(2, 10 * MINUTE + 1_000, 9_000), 10 * MINUTE + 1_000),
    );
    assert_eq!(rows_of(&state), ["docs", "#35", "#41"]);
    show(
        &mut state,
        at(
            list(3, 10 * MINUTE + 1_000, 10 * MINUTE + 2_000),
            10 * MINUTE + 2_000,
        ),
    );
    assert_eq!(rows_of(&state), ["docs", "#35", "#41"]);
    // A minute after the sort, the next list sorts them again.
    show(
        &mut state,
        at(list(4, 11 * MINUTE, 10 * MINUTE + 2_000), 11 * MINUTE),
    );
    assert_eq!(rows_of(&state), ["#41", "docs", "#35"]);
    // And they hold again from there.
    show(
        &mut state,
        at(
            list(5, 11 * MINUTE, 11 * MINUTE + 1_000),
            11 * MINUTE + 1_000,
        ),
    );
    assert_eq!(rows_of(&state), ["#41", "docs", "#35"]);
    assert_eq!(
        followed(&state),
        Some(PathBuf::from("/cache")),
        "however the rows are sorted, the changes stay where they were"
    );
}

/// While GitHub answers, a list fills in: its worktrees are found to head
/// pull requests, and more pull requests arrive. No row the user can see
/// moves to make room.
#[test]
fn rows_keep_their_places_while_the_list_fills_in() {
    let mut state = State::default();
    let conversation = TerminalId::new();
    state.retarget(Some(conversation));
    // What the transcript names before GitHub has answered.
    show(
        &mut state,
        with_worktrees(
            conversation,
            1,
            vec![row(41, Relation::Created)],
            vec![
                worktree("/docs", None),
                worktree("/retry", None),
                worktree("/cache", None),
            ],
        ),
    );
    assert_eq!(rows_of(&state), ["#41", "docs", "retry", "cache"]);

    // `/retry` heads #38, `/cache` heads #41, and #35 is found. The
    // daemon lists pull requests first, which would move every row.
    show(
        &mut state,
        with_worktrees(
            conversation,
            2,
            vec![
                row(41, Relation::Created),
                row(38, Relation::Pushed),
                row(35, Relation::Updated),
            ],
            vec![
                worktree("/docs", None),
                worktree("/retry", Some(38)),
                worktree("/cache", Some(41)),
            ],
        ),
    );
    // `/retry` became #38 where it was; `/cache` is #41's, so its row
    // joined #41's, and #35 comes after what was shown.
    assert_eq!(rows_of(&state), ["#41", "docs", "#38", "#35"]);
    // Nor does reading their states again.
    state.show_pull_requests(&Observations::default());
    assert_eq!(rows_of(&state), ["#41", "docs", "#38", "#35"]);

    // A relation that changes the daemon's order moves nothing either.
    show(
        &mut state,
        with_worktrees(
            conversation,
            3,
            vec![
                row(35, Relation::Created),
                row(38, Relation::Pushed),
                row(41, Relation::Updated),
            ],
            vec![
                worktree("/docs", None),
                worktree("/retry", Some(38)),
                worktree("/cache", Some(41)),
            ],
        ),
    );
    assert_eq!(rows_of(&state), ["#41", "docs", "#38", "#35"]);

    // Work that leaves takes its row with it; what follows closes up.
    show(
        &mut state,
        with_worktrees(
            conversation,
            4,
            vec![row(41, Relation::Created), row(35, Relation::Updated)],
            vec![worktree("/docs", None), worktree("/cache", Some(41))],
        ),
    );
    assert_eq!(rows_of(&state), ["#41", "docs", "#35"]);

    // Another conversation starts from the daemon's order, even for a
    // worktree the last one showed in a later row.
    let other = TerminalId::new();
    state.retarget(Some(other));
    show(
        &mut state,
        with_worktrees(
            other,
            1,
            vec![row(7, Relation::Created)],
            vec![worktree("/docs", None)],
        ),
    );
    assert_eq!(rows_of(&state), ["#7", "docs"]);
}

/// A worktree that moves to another pull request's branch takes no row
/// from a pull request still listed, so nothing between them moves.
#[test]
fn a_pull_request_keeps_its_row_when_its_worktree_moves_to_another() {
    let mut state = State::default();
    let conversation = TerminalId::new();
    state.retarget(Some(conversation));
    show(
        &mut state,
        with_worktrees(
            conversation,
            1,
            vec![row(1, Relation::Created)],
            vec![worktree("/a", Some(1)), worktree("/docs", None)],
        ),
    );
    show(
        &mut state,
        with_worktrees(
            conversation,
            2,
            vec![row(1, Relation::Created), row(2, Relation::Pushed)],
            vec![worktree("/a", Some(1)), worktree("/docs", None)],
        ),
    );
    assert_eq!(rows_of(&state), ["#1", "docs", "#2"]);
    // `/a` checks out #2's branch.
    show(
        &mut state,
        with_worktrees(
            conversation,
            3,
            vec![row(1, Relation::Created), row(2, Relation::Pushed)],
            vec![worktree("/a", Some(2)), worktree("/docs", None)],
        ),
    );
    assert_eq!(rows_of(&state), ["#1", "docs", "#2"]);
}

fn merged_pull_request(number: u64) -> ConversationPullRequest {
    let mut merged = row(number, Relation::Created);
    merged.pull_request.as_mut().unwrap().state = PullRequestState::Merged;
    merged
}

/// The numbers `entries` lists, with `merged` for the row the merged
/// pull requests fold into and `more` for the one that lists more.
fn labels(entries: &[Entry<'_>]) -> Vec<String> {
    entries
        .iter()
        .map(|entry| match entry {
            Entry::Work(work) => named(work),
            Entry::Merged { count, open } => format!("merged {count} {open}"),
            Entry::More { next, hidden } => format!("{hidden} more from {}", named(next)),
        })
        .collect()
}

#[test]
fn a_long_list_folds_its_many_merged_pull_requests_and_a_short_one_stays_flat() {
    let open: Vec<_> = (1..=3)
        .map(|number| row(number, Relation::Created))
        .collect();
    let merged: Vec<_> = (10..=14).map(merged_pull_request).collect();
    fn work(rows: &[ConversationPullRequest]) -> Vec<Work<'_>> {
        rows.iter()
            .map(|row| Work::PullRequest {
                row,
                worktree: None,
            })
            .collect()
    }
    // Five merged of seven stays flat: the list is short.
    let short: Vec<_> = open[..2].iter().chain(&merged).cloned().collect();
    let short = work(&short);
    assert_eq!(entries(&short, None, false, PAGE, &|_| false).len(), 7);
    // Four merged of eight stays flat: too few have merged.
    let few: Vec<_> = open
        .iter()
        .chain(&merged[..4])
        .cloned()
        .chain([row(4, Relation::Created)])
        .collect();
    let few = work(&few);
    assert_eq!(entries(&few, None, false, PAGE, &|_| false).len(), 8);
    // Five merged of eight fold into one row after the rest...
    let long: Vec<_> = open.iter().chain(&merged).cloned().collect();
    let long = work(&long);
    assert_eq!(
        labels(&entries(&long, None, false, PAGE, &|_| false)),
        ["#1", "#2", "#3", "merged 5 false"]
    );
    // ...which lists them beneath it while open.
    assert_eq!(
        labels(&entries(&long, None, true, PAGE, &|_| false)),
        [
            "#1",
            "#2",
            "#3",
            "merged 5 true",
            "#10",
            "#11",
            "#12",
            "#13",
            "#14"
        ]
    );
    // One a pane shows is never folded away with its mark, and doesn't move
    // in the fold it was pressed in.
    let shown = |work: &Work<'_>| work.pull_request().is_some_and(|row| row.number == 12);
    assert_eq!(
        labels(&entries(&long, None, false, PAGE, &shown)),
        ["#1", "#2", "#3", "#12", "merged 4 false"]
    );
    assert_eq!(
        labels(&entries(&long, None, true, PAGE, &shown)),
        labels(&entries(&long, None, true, PAGE, &|_| false))
    );
}

#[test]
fn a_search_finds_folded_work_by_title_number_or_branch() {
    let open: Vec<_> = (1..=3)
        .map(|number| row(number, Relation::Created))
        .collect();
    let mut merged: Vec<_> = (10..=14).map(merged_pull_request).collect();
    merged[2].pull_request.as_mut().unwrap().title = "Bound the Retry budget".into();
    merged[0].pull_request.as_mut().unwrap().title = "Drop the 2024 cache".into();
    let checkout = worktree("/repo/docs-locale", None);
    let mut work: Vec<Work<'_>> = open
        .iter()
        .chain(&merged)
        .map(|row| Work::PullRequest {
            row,
            worktree: None,
        })
        .collect();
    work.push(Work::Worktree(&checkout));
    // The query arrives lowercased, and matches the folded #12.
    assert_eq!(
        labels(&entries(&work, Some("retry"), false, PAGE, &|_| false)),
        ["#12"]
    );
    // Digits, with or without #, find a number by its start.
    assert_eq!(
        labels(&entries(&work, Some("#1"), false, PAGE, &|_| false)),
        ["#1", "#10", "#11", "#12", "#13", "#14"]
    );
    assert_eq!(
        labels(&entries(&work, Some("13"), false, PAGE, &|_| false)),
        ["#13"]
    );
    // The # typed on the way to one finds every pull request, and nothing
    // else.
    assert_eq!(
        labels(&entries(&work, Some("#"), false, PAGE, &|_| false)),
        ["#1", "#2", "#3", "#10", "#11", "#12", "#13", "#14"]
    );
    // Bare digits find a title holding them too; with # only a number.
    assert_eq!(
        labels(&entries(&work, Some("2024"), false, PAGE, &|_| false)),
        ["#10"]
    );
    assert!(entries(&work, Some("#2024"), false, PAGE, &|_| false).is_empty());
    // A worktree by its branch or folder.
    assert_eq!(
        entries(&work, Some("docs-loc"), false, PAGE, &|_| false).len(),
        1,
        "the worktree, by its folder"
    );
    assert!(entries(&work, Some("nothing like it"), false, PAGE, &|_| false).is_empty());
}

/// The merged pull requests a search finds and an open fold lists stop at the
/// limit, before a row for the rest. One of those a pane shows stays listed,
/// and so does all that hasn't merged, wherever it stands among them.
#[test]
fn a_search_and_an_open_fold_stop_at_the_limit() {
    let open = (1..=3).map(|number| row(number, Relation::Created));
    let rows: Vec<_> = open
        .chain((10..=14).map(merged_pull_request))
        .chain([row(15, Relation::Created)])
        .collect();
    let work: Vec<Work<'_>> = rows
        .iter()
        .map(|row| Work::PullRequest {
            row,
            worktree: None,
        })
        .collect();
    let listed = |query, limit, in_pane: u64| {
        let shown = |work: &Work<'_>| work.pull_request().is_some_and(|row| row.number == in_pane);
        labels(&entries(&work, query, true, limit, &shown))
    };
    let above = ["#1", "#2", "#3", "#15", "merged 5 true"];
    assert_eq!(
        listed(None, 2, 0),
        [&above[..], &["#10", "#11", "3 more from #12"]].concat()
    );
    assert_eq!(
        listed(None, 2, 13),
        [&above[..], &["#10", "#11", "#13", "2 more from #12"]].concat()
    );
    assert_eq!(
        listed(None, 5, 0),
        [&above[..], &["#10", "#11", "#12", "#13", "#14"]].concat()
    );
    assert_eq!(
        listed(Some("#1"), 2, 0),
        ["#1", "#15", "#10", "#11", "3 more from #12"]
    );
}

#[test]
fn a_worktree_with_its_pull_request_is_one_row() {
    let mut state = State::default();
    let conversation = TerminalId::new();
    state.retarget(Some(conversation));
    state.update(
        with_worktrees(
            conversation,
            1,
            vec![row(7, Relation::Created)],
            vec![
                worktree("/repo/fix", Some(7)),
                worktree("/repo/notes", None),
            ],
        ),
        &Observations::default(),
    );
    let work = state.work();
    assert_eq!(work.len(), 2, "{work:?}");
    assert!(work.iter().any(|work| matches!(
        work,
        Work::PullRequest { row, worktree: Some(worktree) }
            if row.number == 7 && worktree.path == Path::new("/repo/fix")
    )));
    assert!(work.iter().any(
        |work| matches!(work, Work::Worktree(worktree) if worktree.path == Path::new("/repo/notes"))
    ));
}

#[test]
fn releasing_after_a_work_row_moves_does_not_open_the_row_that_replaced_it() {
    use cosmic::iced::{
        Point, Rectangle, Size,
        advanced::{Layout, Shell, clipboard, layout, widget::Tree},
        mouse,
    };

    let state = State::default();
    let choices = Choices::default();
    let card = CardId::new();
    let docs = worktree("/docs", None);
    let cache = worktree("/cache", None);
    let render = |work: &[Work<'_>]| {
        let entries: Vec<Entry<'_>> = work.iter().copied().map(Entry::Work).collect();
        let rows = view(
            card,
            &state,
            &choices,
            &entries,
            false,
            &|_| false,
            &|_| true,
            &|_| None,
            &|_| false,
            &|_| false,
            &|_| None,
        );
        crate::interaction::keyed_list_rows_with_spacing(rows, ROW_SPACING)
    };
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let viewport = Rectangle::with_size(Size::new(260.0, 400.0));
    let cursor = mouse::Cursor::Available(Point::new(20.0, design::DENSE_ROW_HEIGHT / 2.0));
    let update = |element: &mut Element<'_, Action>, tree: &mut Tree, event| {
        let layout = element.as_widget_mut().layout(
            tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            tree,
            &iced::Event::Mouse(event),
            Layout::new(&layout),
            cursor,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        messages
    };

    let mut before = render(&[Work::Worktree(&docs), Work::Worktree(&cache)]);
    let mut tree = Tree::new(before.as_widget());
    let press = mouse::Event::ButtonPressed(mouse::Button::Left);
    let release = mouse::Event::ButtonReleased(mouse::Button::Left);
    assert!(update(&mut before, &mut tree, press).is_empty());

    let mut after = render(&[Work::Worktree(&cache), Work::Worktree(&docs)]);
    tree.diff(after.as_widget_mut());
    assert!(update(&mut after, &mut tree, release).is_empty());

    assert!(update(&mut after, &mut tree, press).is_empty());
    let messages = update(&mut after, &mut tree, release);
    assert!(matches!(
        messages.as_slice(),
        [Action::OpenChanges { card: pressed, path }]
            if *pressed == card && path == Path::new("/cache")
    ));
}

/// A long pull request title gives way to its number, and the two run
/// to the row's end at rest, keeping no room for the actions a hover
/// shows over its end; a mark that is present ends them instead.
/// Revealing the actions moves nothing, and a press on one is the
/// action's, not the row's.
#[test]
fn a_pull_request_title_runs_under_its_hidden_actions() {
    use cosmic::iced::{
        Rectangle, Size,
        advanced::{
            Layout, Shell, clipboard, layout,
            widget::{Operation, Tree, operation},
        },
        mouse,
    };

    #[derive(Default)]
    struct Parts {
        texts: Vec<(String, Rectangle)>,
        focusables: Vec<Rectangle>,
    }
    impl Operation for Parts {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn text(&mut self, _: Option<&widget::Id>, bounds: Rectangle, text: &str) {
            self.texts.push((text.to_owned(), bounds));
        }
        fn focusable(
            &mut self,
            _: Option<&widget::Id>,
            bounds: Rectangle,
            _: &mut dyn operation::Focusable,
        ) {
            self.focusables.push(bounds);
        }
    }

    let width = 280.0;
    let viewport = Rectangle::with_size(Size::new(width, 400.0));
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let card = CardId::new();
    let choices = Choices::default();
    let long = |number| {
        let mut long = row(number, Relation::Created);
        long.pull_request.as_mut().unwrap().title =
            format!("Change {number} keys the response cache by locale and more");
        long
    };
    let mut checked = long(2);
    checked.checks = vec![check("lint", CheckState::Failed)];
    checked.diff = Some(crate::work::DiffStat {
        additions: 120,
        deletions: 30,
    });
    for (pull_request, has_diff) in [(long(1), false), (checked, true)] {
        let title = pull_request
            .pull_request
            .as_ref()
            .map(|pr| pr.title.clone())
            .unwrap();
        let number = format!("#{}", pull_request.number);
        let mut state = State::default();
        let conversation = TerminalId::new();
        state.retarget(Some(conversation));
        state.update(
            with_worktrees(conversation, 1, vec![pull_request], Vec::new()),
            &Observations::default(),
        );
        let work = state.work();
        let entries: Vec<Entry<'_>> = work.iter().copied().map(Entry::Work).collect();
        let rows = view(
            card,
            &state,
            &choices,
            &entries,
            false,
            &|_| false,
            &|_| true,
            &|_| None,
            &|_| true,
            &|_| false,
            &|_| None,
        );
        let mut element = crate::interaction::keyed_list_rows_with_spacing(rows, ROW_SPACING);
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let parts = |element: &mut Element<'_, Action>, tree: &mut Tree, node: &layout::Node| {
            let mut parts = Parts::default();
            element
                .as_widget_mut()
                .operate(tree, Layout::new(node), &renderer, &mut parts);
            let text = |said: &str| {
                parts
                    .texts
                    .iter()
                    .find(|(text, _)| text == said)
                    .unwrap_or_else(|| panic!("{said:?} is laid out in {:?}", parts.texts))
                    .1
            };
            let added = parts
                .texts
                .iter()
                .find(|(text, _)| text == "+120")
                .map(|(_, bounds)| *bounds);
            let removed = parts
                .texts
                .iter()
                .find(|(text, _)| text == "−30")
                .map(|(_, bounds)| *bounds);
            (
                text(&title),
                text(&number),
                added,
                removed,
                parts.focusables,
            )
        };
        let (resting, subtitle_num, added, removed, focusables) =
            parts(&mut element, &mut tree, &node);
        let [row, .., browser] = focusables[..] else {
            panic!("the row and its actions: {focusables:?}");
        };
        assert_eq!(row.height, list::two_line_height(), "two-line PR row");
        assert!(
            subtitle_num.y >= resting.y + resting.height - 0.5,
            "number {subtitle_num:?} sits on the second line below title {resting:?}"
        );
        let content_end = row.x + row.width - list::INSET;
        assert!(
            (subtitle_num.x + subtitle_num.width - content_end).abs() < 0.5,
            "number {subtitle_num:?} ends the second line at {content_end}"
        );
        // Its marks are on the second line, so the title, with marks or
        // without, runs the full row.
        assert!(
            (resting.x + resting.width - content_end).abs() < 0.5,
            "{title:?} {resting:?} takes the full row up to {content_end}"
        );
        if has_diff {
            let added = added.expect("added LOC shown on second line");
            let removed = removed.expect("removed LOC shown on second line");
            assert!(
                (added.x - resting.x).abs() < 0.5,
                "LOC {added:?} leads the second line under the title {resting:?}"
            );
            assert!(
                removed.x >= added.x + added.width,
                "removed LOC {removed:?} follows added LOC {added:?}"
            );
            assert!(
                subtitle_num.x >= removed.x + removed.width,
                "number {subtitle_num:?} follows the LOC {removed:?}"
            );
        } else {
            assert!(added.is_none() && removed.is_none());
        }
        assert!(
            ((browser.x + browser.width) - (row.x + row.width)).abs() < 0.5,
            "hover browser action {browser:?} sits flush with row right edge {:?}",
            row.x + row.width
        );
        // The pointer over the shown browser action, over the end of the
        // title, opens the pull request rather than the row.
        let at = browser.center();
        let send = |element: &mut Element<'_, Action>,
                    tree: &mut Tree,
                    node: &layout::Node,
                    event: iced::Event| {
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                tree,
                &event,
                Layout::new(node),
                mouse::Cursor::Available(at),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            messages
        };
        send(
            &mut element,
            &mut tree,
            &node,
            iced::Event::Mouse(mouse::Event::CursorMoved { position: at }),
        );
        // Actions revealed by hover take a press once a frame has shown them (#8205).
        send(
            &mut element,
            &mut tree,
            &node,
            iced::Event::Window(iced::window::Event::RedrawRequested(
                std::time::Instant::now(),
            )),
        );
        let mut messages = send(
            &mut element,
            &mut tree,
            &node,
            iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        );
        messages.extend(send(
            &mut element,
            &mut tree,
            &node,
            iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ));
        assert!(
            matches!(messages.as_slice(), [Action::OpenInBrowser(_)]),
            "{title:?}: {messages:?}"
        );
    }
}

/// Work lists the pull requests the conversation worked on, each with the
/// worktree that heads it, then the worktrees left over. A pull request it
/// only mentioned is no work of its own.
#[test]
fn work_lists_pull_requests_with_their_worktrees_then_lone_worktrees() {
    let mut state = State::default();
    let conversation = TerminalId::new();
    state.retarget(Some(conversation));
    show(
        &mut state,
        with_worktrees(
            conversation,
            1,
            vec![
                row(1, Relation::Created),
                row(2, Relation::Pushed),
                row(3, Relation::Mentioned),
            ],
            vec![worktree("/feature", Some(2)), worktree("/scratch", None)],
        ),
    );
    assert_eq!(rows_of(&state), ["#1", "#2", "scratch"]);
    assert_eq!(state.work_count(), 3);
    let work = state.work();
    assert_eq!(work[0].worktree(), None);
    assert_eq!(work[1].worktree(), Some(Path::new("/feature")));
    let mentioned = |number| PullRequestKey {
        repository: repo("ME"),
        number,
    };
    assert!(work[1].is(&mentioned(2)), "in whatever case it is named");
    assert!(!work[1].is(&mentioned(1)));

    show(
        &mut state,
        listed(conversation, 2, vec![row(3, Relation::Mentioned)], false),
    );
    assert!(state.work().is_empty());
    assert!(!state.lists_work());
}

/// The changes and files show the worktree asked for, else the one the
/// conversation runs in when it edited that, else the first it edited, and
/// only ever one Projects lists.
#[test]
fn changes_show_the_worktree_asked_for_then_where_the_chat_runs_then_the_first() {
    let mut state = State::default();
    let mut choices = Choices::default();
    let conversation = TerminalId::new();
    state.retarget(Some(conversation));
    show(
        &mut state,
        with_worktrees(
            conversation,
            1,
            vec![row(1, Relation::Created), row(2, Relation::Pushed)],
            vec![worktree("/feature", Some(2)), worktree("/scratch", None)],
        ),
    );
    let everywhere = |_: &Path| true;
    let here = Some("/scratch");
    assert_eq!(
        changes_at(&state, &choices, here, &everywhere),
        Some(PathBuf::from("/scratch"))
    );
    // Nor is a conversation held to a folder it has not edited.
    for here in [None, Some("/main")] {
        assert_eq!(
            changes_at(&state, &choices, here, &everywhere),
            Some(PathBuf::from("/feature"))
        );
    }
    assert_eq!(
        changes_at(&state, &choices, None, &|path| path
            != Path::new("/feature")),
        Some(PathBuf::from("/scratch"))
    );
    assert_eq!(changes_at(&state, &choices, here, &|_| false), None);

    state.choose_changes(&mut choices, "/feature".into());
    assert_eq!(
        changes_at(&state, &choices, here, &everywhere),
        Some(PathBuf::from("/feature"))
    );
    // One no longer listed gives way rather than showing nothing.
    state.choose_changes(&mut choices, "/gone".into());
    assert_eq!(
        changes_at(&state, &choices, here, &everywhere),
        Some(PathBuf::from("/scratch"))
    );
}

/// Each conversation keeps the worktree asked for in it and how many merged
/// pull requests, and returning to it, in this pane or another, shows those
/// again.
#[test]
fn each_conversation_keeps_what_was_chosen_in_it() {
    let mut state = State::default();
    let mut choices = Choices::default();
    let (first, second) = (TerminalId::new(), TerminalId::new());
    let shown = |state: &mut State, choices: &Choices, conversation| {
        state.retarget(Some(conversation));
        show(
            state,
            with_worktrees(
                conversation,
                1,
                Vec::new(),
                vec![worktree("/a", None), worktree("/b", None)],
            ),
        );
        changes_at(state, choices, None, &|_| true)
    };
    assert_eq!(shown(&mut state, &choices, first), Some("/a".into()));
    state.choose_changes(&mut choices, "/b".into());
    state.list_more_merged(&mut choices);
    assert_eq!(
        shown(&mut state, &choices, second),
        Some("/a".into()),
        "a chat nothing was chosen in starts at its first"
    );
    assert_eq!(state.more_merged(&choices), 0);
    state.list_more_merged(&mut choices);
    state.list_more_merged(&mut choices);
    assert_eq!(shown(&mut state, &choices, first), Some("/b".into()));
    assert_eq!(state.more_merged(&choices), PAGE);
    // The merged pull requests fold in every chat at once.
    choices.start_merged_over();
    for conversation in [first, second] {
        state.retarget(Some(conversation));
        assert_eq!(state.more_merged(&choices), 0);
    }
}

/// One pull request's checks are listed at a time, beneath its row, until
/// asked for again; one with none has nothing to list.
#[test]
fn one_pull_requests_checks_are_listed_at_a_time() {
    let mut state = State::default();
    let mut choices = Choices::default();
    let conversation = TerminalId::new();
    state.retarget(Some(conversation));
    let checked = |number| {
        let mut checked = row(number, Relation::Created);
        checked.checks = vec![check("lint", CheckState::Pending)];
        checked
    };
    state.update(
        listed(
            conversation,
            1,
            vec![checked(1), checked(2), row(3, Relation::Created)],
            true,
        ),
        &Observations::default(),
    );
    let listed_for = |state: &State, choices: &Choices| {
        state
            .rows()
            .iter()
            .filter(|row| state.checks_listed(choices, row))
            .map(|row| row.number)
            .collect::<Vec<_>>()
    };
    let key = |number| PullRequestKey {
        repository: repo("me"),
        number,
    };
    assert!(listed_for(&state, &choices).is_empty(), "until asked for");
    state.toggle_checks(&mut choices, key(1));
    assert_eq!(listed_for(&state, &choices), [1]);
    state.toggle_checks(&mut choices, key(2));
    assert_eq!(listed_for(&state, &choices), [2]);
    state.toggle_checks(&mut choices, key(3));
    assert!(listed_for(&state, &choices).is_empty(), "it has none");
    state.toggle_checks(&mut choices, key(2));
    assert_eq!(listed_for(&state, &choices), [2]);
    state.toggle_checks(&mut choices, key(2));
    assert!(listed_for(&state, &choices).is_empty());
}

/// An open pull request's checks and review are glyphs that say in
/// words what they mark; a closed one's no longer matter.
#[test]
fn an_open_pull_request_marks_its_checks_and_review() {
    let mut open = row(1, Relation::Created);
    open.checks = vec![
        check("lint", CheckState::Failed),
        check("test", CheckState::Passed),
        check("build", CheckState::Passed),
    ];
    open.pull_request.as_mut().unwrap().review = Some(crate::work::Review::ChangesRequested);
    let said: Vec<String> = pull_request_marks(&open, None, true)
        .into_iter()
        .map(|(_, said)| said)
        .collect();
    assert_eq!(said, ["Checks: 1 failing, 2 passed", "Changes requested"]);
    let mut merged = open.clone();
    merged.pull_request.as_mut().unwrap().state = PullRequestState::Merged;
    assert!(pull_request_marks(&merged, None, true).is_empty());
    // How its worktree differs from it leads, while it is open: commits
    // not pushed to it, then its own not pulled here.
    let mut reworked = worktree("/rework", Some(1));
    reworked.head_comparison = Some(crate::work::HeadComparison {
        unpushed: Some(true),
        unpulled: Some(true),
    });
    let said: Vec<String> = pull_request_marks(&open, Some(&reworked), true)
        .into_iter()
        .map(|(_, said)| said)
        .collect();
    assert_eq!(
        said,
        [
            "Commits here that aren't in the pull request",
            "Pull request has commits not pulled here",
            "Checks: 1 failing, 2 passed",
            "Changes requested"
        ]
    );
    // Without a worktree here there is nothing local to push.
    assert_eq!(pull_request_marks(&open, None, true).len(), 2);
    assert!(pull_request_marks(&merged, Some(&reworked), true).is_empty());
    open.checks.clear();
    open.pull_request.as_mut().unwrap().review = None;
    // Not known to be unpushed is not marked so.
    reworked.head_comparison = Some(crate::work::HeadComparison {
        unpushed: None,
        unpulled: Some(true),
    });
    let said: Vec<String> = pull_request_marks(&open, Some(&reworked), true)
        .into_iter()
        .map(|(_, said)| said)
        .collect();
    assert_eq!(said, ["Pull request has commits not pulled here"]);
    reworked.head_comparison = Some(crate::work::HeadComparison::default());
    assert!(pull_request_marks(&open, Some(&reworked), true).is_empty());
}

/// A row's accessible name says what its glyphs and number draw, what
/// its tooltips hold, and what pressing it will do. How the
/// conversation came to list it is not said anywhere.
#[test]
fn a_rows_name_says_its_state_number_marks_and_changes() {
    let list = ConversationPullRequests {
        issues: Vec::new(),
        generated_at_unix_ms: 0,
        repository: Some(repo("me")),
        pull_requests: Vec::new(),
        transcript: TranscriptCoverage::Complete,
        forge_error: None,
        worktrees: Vec::new(),
    };
    let list = Some(&list);
    let mut draft = row(9, Relation::Edited);
    draft.pull_request.as_mut().unwrap().draft = true;
    draft.pull_request.as_mut().unwrap().review = Some(crate::work::Review::Required);
    draft.checks = vec![check("test", CheckState::Pending)];
    draft.diff = Some(crate::work::DiffStat {
        additions: 120,
        deletions: 30,
    });
    let mut checked_out = worktree("/repo/fix-cache", Some(9));
    checked_out.changed_paths = Some(2);
    checked_out.diff = Some(crate::work::DiffStat {
        additions: 8,
        deletions: 17,
    });
    checked_out.head_comparison = Some(crate::work::HeadComparison {
        unpushed: Some(true),
        unpulled: None,
    });
    let work = Work::PullRequest {
        row: &draft,
        worktree: Some(&checked_out),
    };
    let parts = row_parts(list, 0, work, &|_| true, &|_| Some(4));
    assert_eq!(
        parts.files,
        Some((4, "4 files changed".to_owned())),
        "the pull request's files are counted on the second line, not the worktree's"
    );
    assert_eq!(
        parts.subtitle_number.as_deref(),
        Some("#9"),
        "number sits on the second line"
    );
    assert_eq!(
        parts.subtitle_diff.as_deref(),
        Some("+120 −30"),
        "LOC counts sit on the second line"
    );
    // The branch and folder are on the title's hover and the counts' words
    // on theirs, which leaves each mark to its own tooltip.
    assert_eq!(
        parts.label_tip.as_deref(),
        Some("Branch repo/fix-cache\n/repo/fix-cache")
    );
    assert_eq!(
        parts.counts_tip.as_deref(),
        Some("4 files changed\n+120 −30 lines in the pull request")
    );
    assert!(parts.uncommitted_mark, "its worktree's changes are a mark");
    const DRAWN: &str = "4 files changed, Commits here that aren't in the pull request, \
         Checks: 1 running, Review required, 2 uncommitted changes, +8 −17, \
         +120 −30 lines in the pull request";
    assert_eq!(
        parts.described(false, false),
        format!("Show Change 9, draft, #9, {DRAWN}")
    );
    assert_eq!(
        parts.described(false, true),
        format!("Show Change 9, draft, #9 on GitHub, {DRAWN}")
    );
    assert_eq!(
        parts.described(true, false),
        format!("Change 9, draft, #9, shown in a pane, {DRAWN}")
    );
    assert_eq!(
        parts.described(true, true),
        format!("Show Change 9, draft, #9 on GitHub, shown in a pane, {DRAWN}")
    );

    // A merged one says nothing of its checks.
    let mut merged = row(3, Relation::Created);
    merged.pull_request.as_mut().unwrap().state = PullRequestState::Merged;
    merged.checks = vec![check("test", CheckState::Passed)];
    let work = Work::PullRequest {
        row: &merged,
        worktree: None,
    };
    assert_eq!(
        row_parts(list, 0, work, &|_| true, &|_| None).described(false, true),
        "Show Change 3, merged, #3 on GitHub"
    );
    // One an agent of the chat's did says so on hover and aloud.
    merged.by_subagent = true;
    let work = Work::PullRequest {
        row: &merged,
        worktree: None,
    };
    let parts = row_parts(list, 0, work, &|_| true, &|_| None);
    assert_eq!(
        parts.label_tip.as_deref(),
        Some("An agent of this chat opened it")
    );
    assert_eq!(
        parts.described(false, false),
        "Show Change 3, merged, #3, An agent of this chat opened it"
    );
    merged.by_subagent = false;
    // Its glyph shows it finished, so the number stands alone; the
    // state is read out but not written beside the glyph.
    merged.relation = Relation::Pushed;
    let work = Work::PullRequest {
        row: &merged,
        worktree: None,
    };
    assert_eq!(
        row_parts(list, 0, work, &|_| true, &|_| None)
            .subtitle_number
            .as_deref(),
        Some("#3")
    );
    merged.pull_request.as_mut().unwrap().state = PullRequestState::Closed;
    let work = Work::PullRequest {
        row: &merged,
        worktree: None,
    };
    let parts = row_parts(list, 0, work, &|_| true, &|_| None);
    assert_eq!(parts.subtitle_number.as_deref(), Some("#3"));
    assert_eq!(parts.subtitle_diff, None);
    assert_eq!(parts.described(false, false), "Show Change 3, closed, #3");

    // Another repository is named with its number, on the second line.
    let mut upstream = row(4, Relation::Reviewed);
    upstream.repository = repo("upstream");
    let work = Work::PullRequest {
        row: &upstream,
        worktree: None,
    };
    let parts = row_parts(list, 0, work, &|_| true, &|_| None);
    assert_eq!(parts.subtitle_number.as_deref(), Some("upstream/repo#4"));
    assert_eq!(
        parts.described(false, false),
        "Show Change 4, open, upstream/repo#4"
    );
    // Not yet read, it is named by its number, with no subtitle number
    // to repeat it.
    upstream.pull_request = None;
    let work = Work::PullRequest {
        row: &upstream,
        worktree: None,
    };
    let parts = row_parts(list, 0, work, &|_| true, &|_| None);
    assert_eq!(parts.subtitle_number, None);
    assert_eq!(
        parts.described(false, false),
        "Show upstream/repo#4, state unknown"
    );

    // A worktree Projects doesn't list draws no mark for it: its
    // folder's tooltip says why, and its name says so aloud.
    let edited = worktree("/repo/notes", None);
    let work = Work::Worktree(&edited);
    let parts = row_parts(list, 0, work, &|_| false, &|_| None);
    assert_eq!(
        parts.described(true, false),
        "repo/notes, shown in a pane, 1 uncommitted change, not in Projects"
    );
    let listed = row_parts(list, 0, work, &|_| true, &|_| None);
    assert_eq!(
        listed.described(true, false),
        "repo/notes, shown in a pane, 1 uncommitted change"
    );
    // A lone worktree counts its uncommitted files on its second line,
    // in full on hover, rather than marking them.
    assert_eq!(
        listed.files,
        Some((1, "1 file with uncommitted changes".to_owned()))
    );
    assert_eq!(listed.counts_tip.as_deref(), Some("1 uncommitted change"));
    assert!(!listed.uncommitted_mark);
    assert!(
        parts
            .label_tip
            .as_deref()
            .is_some_and(|tip| tip.ends_with("Not in Projects, so its changes are not shown here")),
        "{:?}",
        parts.label_tip
    );
    // A clean one has no mark at all.
    let mut clean = edited.clone();
    clean.changed_paths = Some(0);
    assert_eq!(uncommitted(&clean), None);
    let clean_parts = row_parts(list, 0, Work::Worktree(&clean), &|_| true, &|_| None);
    assert_eq!(clean_parts.files, None);
}

#[test]
fn a_rows_number_and_link_name_its_pull_request() {
    let mut delegated = row(2, Relation::Created);
    delegated.by_subagent = true;
    let list = ConversationPullRequests {
        issues: Vec::new(),
        generated_at_unix_ms: 0,
        repository: Some(repo("me")),
        pull_requests: Vec::new(),
        transcript: TranscriptCoverage::Complete,
        forge_error: None,
        worktrees: Vec::new(),
    };
    assert_eq!(number_label(Some(&list), &delegated), "#2");
    delegated.repository = repo("upstream");
    delegated.pull_request = None;
    assert_eq!(number_label(Some(&list), &delegated), "upstream/repo#2");
    assert!(
        matches!(open(&delegated, false), Some(Action::Open { repository, number: 2, url, .. })
            if repository == repo("upstream")
                && url.as_str() == "https://github.com/upstream/repo/pull/2")
    );
    delegated.repository = GitHubRepoKey::new("ghe.example", None, "me", "repo").unwrap();
    assert_eq!(
        number_label(Some(&list), &delegated),
        "ghe.example/me/repo#2"
    );
}

/// The button on a pull request's row says where it opens: the review
/// pane when Projects would open it there, else the browser.
#[test]
fn a_rows_button_says_where_it_opens_the_pull_request() {
    assert_eq!(open_label(7, true), "Review #7");
    assert_eq!(open_label(7, false), "Open #7 in browser");
}

/// Only an open pull request that is no draft has a merge to offer.
#[test]
fn a_row_offers_to_merge_only_what_is_ready_for_review() {
    let mut ready = row(9, Relation::Created);
    assert!(offers_merging(&ready));
    ready.pull_request.as_mut().unwrap().head_oid = "c".repeat(40);
    let asked = asked_to_merge(&ready);
    assert_eq!(asked.pull_request, key_of(&ready));
    assert_eq!(asked.shown, Some("c".repeat(40)), "the commit it lists");
    ready.pull_request.as_mut().unwrap().draft = true;
    assert!(!offers_merging(&ready));
    let mut merged = row(9, Relation::Created);
    merged.pull_request.as_mut().unwrap().state = PullRequestState::Merged;
    assert!(!offers_merging(&merged));
    let mut unread = row(9, Relation::Created);
    unread.pull_request = None;
    assert!(!offers_merging(&unread));
}

/// A row's menu opens its pull request and copies it each way, then
/// shows, copies and opens its worktree; it offers only what the row
/// has.
#[test]
fn a_rows_menu_offers_what_the_row_has() {
    fn labels(entries: &[MenuEntry]) -> Vec<String> {
        entries
            .iter()
            .flat_map(|entry| {
                entry
                    .divided
                    .then(|| "—".to_owned())
                    .into_iter()
                    .chain([match entry.within {
                        Some(folder) => format!("{folder} › {}", entry.label),
                        None => entry.label.to_string(),
                    }])
            })
            .collect()
    }
    const COPIES: [&str; 5] = [
        "Copy › Number",
        "Copy › Link",
        "Copy › Markdown link",
        "Copy › Title and link",
        "Copy › Branch name",
    ];
    let card = CardId::new();
    let pull_request = row(9, Relation::Created);
    let mut checked_out = worktree("/repo/fix-cache", Some(9));
    checked_out.branch = Some("fix/cache".into());
    let work = Work::PullRequest {
        row: &pull_request,
        worktree: Some(&checked_out),
    };
    let entries = menu_entries(card, work, true, true, false, None, None);
    let expected: Vec<&str> = [
        "Review pull request",
        "Merge pull request",
        "Open in browser",
    ]
    .into_iter()
    .chain(COPIES)
    .chain(["—", "View changes", "Copy path", "Show in file manager"])
    .collect();
    assert_eq!(labels(&entries), expected, "its branch is copied with it");
    let action = |label: &str| {
        entries
            .iter()
            .find(|entry| entry.label == label)
            .map(|entry| entry.action.clone())
    };
    assert!(matches!(
        action("Review pull request"),
        Some(Action::Open {
            number: 9,
            changes: true,
            ..
        })
    ));
    assert!(matches!(
        action("Link"),
        Some(Action::CopyPullRequests {
            card: copied,
            copying: Copying::One(key),
            format: Some(CopyAs::Link),
        }) if copied == card && work.is(&key)
    ));
    assert!(matches!(
        action("Copy path"),
        Some(Action::Copy { text, .. }) if text == "/repo/fix-cache"
    ));
    assert!(matches!(
        action("Show in file manager"),
        Some(Action::OpenFolder(path)) if path == Path::new("/repo/fix-cache")
    ));
    assert!(matches!(
        action("View changes"),
        Some(Action::OpenChanges { card: shown, path })
            if shown == card && path == Path::new("/repo/fix-cache")
    ));

    // Out of Projects' reach, its worktree has no changes to show here.
    let unlisted = menu_entries(card, work, false, true, false, None, None);
    let expected: Vec<&str> = [
        "Review pull request",
        "Merge pull request",
        "Open in browser",
    ]
    .into_iter()
    .chain(COPIES)
    .chain(["—", "Copy path", "Show in file manager"])
    .collect();
    assert_eq!(labels(&unlisted), expected);

    // Not reviewable here, with no worktree: only its link, and its
    // branch once GitHub names it.
    let elsewhere = Work::PullRequest {
        row: &pull_request,
        worktree: None,
    };
    let expected: Vec<&str> = ["Merge pull request", "Open in browser"]
        .into_iter()
        .chain(COPIES)
        .collect();
    assert_eq!(
        labels(&menu_entries(
            card, elsewhere, false, false, true, None, None
        )),
        expected
    );
    assert_eq!(
        labels(&menu_entries(
            card, elsewhere, false, false, false, None, None
        )),
        &expected[..expected.len() - 1],
        "no branch to copy"
    );
    // A worktree with no pull request copies its branch on its own.
    let mut notes = worktree("/repo/notes", None);
    notes.branch = Some("docs/notes".into());
    let entries = menu_entries(card, Work::Worktree(&notes), true, false, false, None, None);
    assert_eq!(
        labels(&entries),
        [
            "View changes",
            "Copy branch",
            "Copy path",
            "Show in file manager"
        ]
    );
    assert!(matches!(
        &entries[1].action,
        Action::Copy { text, .. } if text == "docs/notes"
    ));
    // A worktree on a detached head has no branch to copy.
    let mut detached = worktree("/repo/notes", None);
    detached.branch = None;
    assert_eq!(
        labels(&menu_entries(
            card,
            Work::Worktree(&detached),
            true,
            false,
            false,
            None,
            None
        )),
        ["View changes", "Copy path", "Show in file manager"]
    );
    // A candidate filed from the worktree is opened first.
    let candidate = uuid::Uuid::new_v4();
    let entries = menu_entries(
        card,
        Work::Worktree(&detached),
        true,
        false,
        false,
        Some(candidate),
        None,
    );
    assert_eq!(
        labels(&entries),
        [
            "Open candidate",
            "—",
            "View changes",
            "Copy path",
            "Show in file manager"
        ]
    );
    assert!(matches!(
        entries[0].action,
        Action::OpenCandidate(id) if id == candidate
    ));
}

/// In a device window the worktree is on the device, so its folder is
/// offered as the device's files, as the sidebar's Browse files is.
#[test]
fn a_device_windows_menu_browses_the_worktree_on_the_device() {
    let detached = worktree("/device/repo/notes", None);
    let entries = menu_entries(
        CardId::new(),
        Work::Worktree(&detached),
        true,
        false,
        false,
        None,
        Some("fixture-device"),
    );
    let last = entries.last().expect("a worktree's entries");
    assert_eq!(last.label, "Browse files on fixture-device");
    assert!(matches!(
        &last.action,
        Action::OpenFolder(path) if path == Path::new("/device/repo/notes")
    ));
}

#[test]
fn hold_pull_requests_caches_next_lapse_until_crossed_or_list_changes() {
    let conversation = TerminalId::new();
    let mut pr = row(10, Relation::Created);
    pr.observed_at_unix_ms = Some(1_000);
    let expected_lapse = crate::sidebar::WorktreePullRequestState::Open.holds_until(Some(1_000));

    let mut state = State::default();
    assert!(state.retarget(Some(conversation)));
    state.update(
        listed(conversation, 1, vec![pr], true),
        &Observations::default(),
    );

    assert_eq!(state.lapses_at, None);
    assert_eq!(state.hold_pull_requests(1_500), Some(expected_lapse));
    assert_eq!(state.lapses_at, Some(Some(expected_lapse)));
    // Before the cached lapse timestamp, the cached value is reused.
    assert_eq!(
        state.hold_pull_requests(expected_lapse - 1),
        Some(expected_lapse)
    );
    // At/after lapse, the cache recomputes and clears the elapsed deadline.
    assert_eq!(state.hold_pull_requests(expected_lapse), None);
    assert_eq!(state.lapses_at, Some(None));
    // Moving the clock backward invalidates the cached elapsed result.
    assert_eq!(state.hold_pull_requests(1_500), Some(expected_lapse));

    // A newer list invalidates the cached lapse timestamp.
    let mut newer = row(10, Relation::Created);
    newer.observed_at_unix_ms = Some(2_000);
    let newer_lapse = crate::sidebar::WorktreePullRequestState::Open.holds_until(Some(2_000));
    state.update(
        listed(conversation, 2, vec![newer], false),
        &Observations::default(),
    );
    assert_eq!(state.lapses_at, None);
    assert_eq!(state.hold_pull_requests(2_500), Some(newer_lapse));
}

#[test]
fn merged_pull_request_shows_changed_files_from_daemon_without_open_project() {
    let mut merged = merged_pull_request(42);
    merged.diff = Some(crate::work::DiffStat {
        additions: 18,
        deletions: 7,
    });
    merged.changed_files = Some(5);
    let list = ConversationPullRequests {
        generated_at_unix_ms: 0,
        repository: Some(repo("me")),
        pull_requests: vec![merged.clone()],
        issues: Vec::new(),
        transcript: crate::work::TranscriptCoverage::Complete,
        forge_error: None,
        worktrees: Vec::new(),
    };
    let work = Work::PullRequest {
        row: &merged,
        worktree: None,
    };
    // Simulate Cagents::pull_request_files with no open projects: daemon's
    // changed_files supplies the count directly.
    let parts = row_parts(Some(&list), 0, work, &|_| false, &|row| row.changed_files);
    assert_eq!(parts.files, Some((5, "5 files changed".to_owned())));
    assert_eq!(
        parts.described(false, false),
        "Show Change 42, merged, #42, 5 files changed, +18 −7 lines in the pull request"
    );
}

#[test]
fn expired_checks_are_no_longer_listed_and_the_name_says_the_lapse_once() {
    use crate::sidebar::WorktreePullRequestState;
    use crate::work::{Check, CheckState, Read};

    let conversation = TerminalId::new();
    let mut pr = row(20, Relation::Created);
    pr.observed_at_unix_ms = Some(1_000);
    pr.pull_request.as_mut().unwrap().read = Some(Read::new("me", 1_000));
    pr.checks = vec![Check {
        name: "build".into(),
        workflow: "ci".into(),
        state: CheckState::Failed,
        url: String::new(),
    }];
    let first_lapse = WorktreePullRequestState::Open.holds_until(Some(1_000));
    let extended_at = 10_000;
    let extended_lapse = WorktreePullRequestState::Open.holds_until(Some(extended_at));

    let mut state = State::default();
    assert!(state.retarget(Some(conversation)));
    state.update(
        listed(conversation, 1, vec![pr.clone()], true),
        &Observations::default(),
    );
    assert_eq!(state.hold_pull_requests(1_500), Some(first_lapse));
    let mut choices = Choices::default();
    let key = PullRequestKey {
        repository: pr.repository.clone(),
        number: 20,
    };
    state.toggle_checks(&mut choices, key);
    assert!(state.checks_listed(&choices, &state.rows()[0]));

    // Extend only the lifecycle state via a newer credential-scoped read.
    let mut seen = Observations::default();
    let mut newer = pr.clone();
    newer.pull_request.as_mut().unwrap().read = Some(Read::new("me", extended_at));
    let newer_list = ConversationPullRequests {
        generated_at_unix_ms: extended_at,
        repository: Some(repo("me")),
        pull_requests: vec![newer],
        issues: Vec::new(),
        transcript: crate::work::TranscriptCoverage::Complete,
        forge_error: None,
        worktrees: Vec::new(),
    };
    assert!(seen.take_conversation(&newer_list));
    assert_eq!(state.show_pull_requests(&seen), Some(conversation));

    // At `first_lapse`, state still holds (until `extended_lapse`), while
    // checks have expired: their marks, their toggle and their list all go.
    assert_eq!(state.hold_pull_requests(first_lapse), Some(extended_lapse));
    assert!(!lists_checks(&state.rows()[0], first_lapse));
    assert!(!state.checks_listed(&choices, &state.rows()[0]));

    // At `extended_lapse`, the accessible name uses a single lowercase
    // lapsed sentence without duplicating a capitalized copy.
    assert_eq!(state.hold_pull_requests(extended_lapse), None);
    let work = Work::PullRequest {
        row: &state.rows()[0],
        worktree: None,
    };
    let parts = row_parts(
        state.list.as_deref(),
        extended_lapse,
        work,
        &|_| false,
        &|_| None,
    );
    let described = parts.described(false, false);
    assert!(described.contains(", open as of "), "{described}");
    assert!(
        !described.contains("Open as of "),
        "accessible sentence must not duplicate capitalized lapsed status: {described}"
    );
    assert_eq!(
        described.matches("not confirmed since").count(),
        1,
        "{described}"
    );
    // It draws no counts to point at, so its name says it on hover.
    assert_eq!(parts.counts_tip, None);
    assert!(
        parts
            .label_tip
            .as_deref()
            .is_some_and(|tip| tip.starts_with("Open as of ")),
        "{:?}",
        parts.label_tip
    );
}

/// A run's page says what its chat did with each pull request, how it stands
/// and what isn't in it, and leaves out what it only looked up.
#[test]
fn a_runs_work_says_what_it_did_and_what_is_left() {
    use crate::{automation_ui::WorkItem, sidebar::WorktreePullRequestState};
    let mut state = State::default();
    let conversation = TerminalId::new();
    state.retarget(Some(conversation));
    assert_eq!(state.run_work(), None, "unread is not the same as none");

    let mut opened = row(1, Relation::Created);
    opened.checks = vec![
        check("build", CheckState::Failed),
        check("lint", CheckState::Passed),
    ];
    let mut unread = row(4, Relation::Pushed);
    unread.pull_request = None;
    let mut unscanned = worktree("/unscanned", None);
    unscanned.changed_paths = None;
    let mut clean = worktree("/clean", None);
    clean.changed_paths = Some(0);
    show(
        &mut state,
        with_worktrees(
            conversation,
            1,
            vec![
                opened,
                row(2, Relation::CheckedOut),
                row(3, Relation::Mentioned),
                unread,
            ],
            vec![
                worktree("/first", Some(1)),
                unscanned,
                clean,
                worktree("/switched", Some(2)),
            ],
        ),
    );
    let work = state.changed_run_work().unwrap().unwrap();
    assert_eq!(work, state.run_work().unwrap());
    assert_eq!(state.changed_run_work(), None, "nothing changed since");
    assert_eq!((&work.note, work.unknown), (&None, false));
    let said: Vec<_> = work
        .items
        .iter()
        .map(|item| match item {
            WorkItem::PullRequest {
                title,
                state,
                facts,
                ..
            } => (title.as_str(), *state, facts.as_str()),
            WorkItem::Worktree { branch, facts } => (branch.as_str(), None, facts.as_str()),
        })
        .collect();
    assert_eq!(
        said,
        [
            (
                "Change 1",
                Some(WorktreePullRequestState::Open),
                "Opened #1 · Open · Checks: 1 failing, 1 passed · 1 uncommitted change there now",
            ),
            (
                "switched",
                None,
                "Edited files here · 1 uncommitted change there now · /switched",
            ),
            ("#4", None, "Pushed to #4 · State not known yet"),
            (
                "unscanned",
                None,
                "Edited files here · Changes not known yet · /unscanned",
            ),
            (
                "clean",
                None,
                "Edited files here · Nothing uncommitted there now · /clean",
            ),
        ]
    );

    // A read too old to vouch for them drops the state and its checks.
    state.hold_pull_requests(crate::ui_controls::OPEN_HOLDS_FOR_MS + 1);
    let work = state.changed_run_work().unwrap().unwrap();
    let WorkItem::PullRequest { state, facts, .. } = &work.items[0] else {
        panic!("the pull request comes first");
    };
    assert_eq!(*state, None);
    assert!(
        facts.contains("confirmed since") && !facts.contains("Checks"),
        "{facts}"
    );
}

/// References GitHub hasn't answered for are no proof that a run did nothing.
#[test]
fn a_run_did_no_work_only_once_what_it_names_is_settled() {
    let mut state = State::default();
    let conversation = TerminalId::new();
    state.retarget(Some(conversation));
    show(
        &mut state,
        with_worktrees(conversation, 1, Vec::new(), Vec::new()),
    );
    assert_eq!(state.run_work(), None);

    let Watch::Listed { list, .. } = with_worktrees(conversation, 2, Vec::new(), Vec::new()) else {
        unreachable!()
    };
    // The issues it named show meanwhile, without a claim about the rest.
    let read_at = 1_000;
    let issue = |number: u64| crate::work::ConversationIssue {
        repository: repo(if number == 2 { "other" } else { "me" }),
        number,
        title: format!("Issue {number}"),
        url: format!("https://github.com/me/repo/issues/{number}"),
        state: crate::work::IssueState::Open,
        author: None,
        updated_at: String::new(),
        observed_at_unix_ms: Some(read_at),
    };
    show(
        &mut state,
        Watch::Listed {
            conversation,
            revision: 2,
            list: Arc::new(ConversationPullRequests {
                repository: Some(repo("me")),
                transcript: TranscriptCoverage::Complete,
                issues: (1..=8).map(issue).collect(),
                ..(*list).clone()
            }),
            first: false,
        },
    );
    let lapse = read_at + crate::ui_controls::OPEN_HOLDS_FOR_MS;
    assert_eq!(state.hold_pull_requests(read_at), Some(lapse));
    let work = state.run_work().unwrap();
    assert!(work.items.is_empty() && work.unknown);
    assert_eq!((work.issues.len(), work.more_issues), (6, 2));
    assert_eq!(work.issues[0].facts, "#1 · Open");
    assert_eq!(work.issues[1].facts, "other/repo#2 · Open");
    state.hold_pull_requests(lapse);
    let work = state.run_work().unwrap();
    assert_eq!(
        (work.issues[0].state, work.issues[0].facts.as_str()),
        (None, "#1")
    );

    let settled = Watch::Listed {
        conversation,
        revision: 3,
        list: Arc::new(ConversationPullRequests {
            transcript: TranscriptCoverage::Empty { partial: false },
            ..(*list).clone()
        }),
        first: false,
    };
    show(&mut state, settled);
    let work = state.run_work().unwrap();
    assert!(work.items.is_empty() && !work.unknown);
}

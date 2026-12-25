use super::*;
use cagents::work::{
    Activity, ActivitySource, Checks, Comparison, Dirty, Head, LinearTicket, PullRequest, Session,
    TicketSource, Worktree,
};

const NOW: u64 = 1_800_000_000_000;

pub(super) fn item() -> Item {
    Item {
        project: "/repo/.git".into(),
        project_name: "repo".into(),
        key: ItemKey::Branch("fix/main-12-login".into()),
        branch: Some("fix/main-12-login".into()),
        worktree: Some(Worktree {
            path: "/repo/.worktrees/login".into(),
            primary: false,
            locked: false,
            created_at_unix_ms: None,
        }),
        head: None,
        comparison: Some(Comparison {
            base: "origin/main".into(),
            ahead: 3,
            behind: 1,
        }),
        dirty: Some(Dirty {
            paths: 4,
            conflicted: 1,
            newest_modified_at_unix_ms: Some(NOW - 60_000),
        }),
        pull_request: Some(PullRequest {
            number: 42,
            title: "Fix login".into(),
            url: "https://github.com/me/repo/pull/42".into(),
            state: PullRequestState::Open,
            draft: false,
            head_oid: "a".into(),
            contains_local_head: true,
            checks: Some(Checks {
                passed: 3,
                failed: 1,
                pending: 0,
                ..Default::default()
            }),
            review: Some(Review::Approved),
            updated_at: "2026-10-01T00:00:00Z".into(),
            read: None,
            size: None,
            created_at: None,
            mergeable: None,
        }),
        linear: Some(LinearTicket {
            identifier: Some("MAIN-12".into()),
            title: None,
            url: None,
            source: TicketSource::BranchName,
        }),
        sessions: vec![Session {
            id: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
            provider: Some(cagents::agent::Provider::Claude),
            title: None,
            state: cagents::agent::ActivityState::Working,
            background: None,
            standing: None,
        }],
        last_activity: Some(Activity {
            at_unix_ms: NOW - 60_000,
            source: ActivitySource::Files,
        }),
        error: None,
        column: Column::Active,
        derived: Column::Active,
        pinned: true,
        head_comparison: None,
        subject: None,
        summary: None,
        size: None,
    }
}

fn project(name: &str) -> cagents::work::Project {
    cagents::work::Project {
        repository: format!("/{name}/.git").into(),
        name: name.into(),
        root: Some(format!("/{name}").into()),
        base: Some("origin/main".into()),
        scanned_at_unix_ms: Some(NOW),
        scan_error: None,
        forge: Forge::NotGitHub,
    }
}

fn board(projects: Vec<cagents::work::Project>, items: Vec<Item>) -> Board {
    Board {
        generated_at_unix_ms: NOW,
        stale_after_days: 7,
        projects,
        items,
        linear_unavailable: None,
    }
}

pub(super) fn card(branch: &str, column: Column) -> Item {
    let mut item = item();
    item.key = ItemKey::Branch(branch.into());
    item.branch = Some(branch.into());
    item.column = column;
    item.pinned = false;
    item.linear = None;
    item.worktree = None;
    item
}

static NOBODY: Holders = Holders {
    cards: Vec::new(),
    reading: false,
    sent_back: Vec::new(),
};

fn listing(limit: usize, placed: bool) -> Listing<'static> {
    Listing {
        column: None,
        limit,
        width: super::super::budget::LINE_WIDTH,
        program: "cagents",
        project: None,
        all: false,
        placed,
        non_git: NonGitContext::None,
        current: None,
        holders: &NOBODY,
        holders_unavailable: None,
    }
}

#[test]
fn card_json_states_each_fact_once() {
    let mut card = item();
    card.head = Some(Head {
        oid: "0123456789abcdef0123456789abcdef01234567".into(),
        committed_at_unix_ms: Some(NOW),
    });
    assert_eq!(
        card_json(&card, None, None, Some("origin/main"), Detail::Sparse, NOW),
        json!({
            "card": "fix/main-12-login",
            "project": "repo",
            "column": "active",
            "pinned": true,
            "worktree": "/repo/.worktrees/login",
            "head": "0123456789ab",
            "ahead": 3,
            "behind": 1,
            "changed_paths": 4,
            "conflicted_paths": 1,
            "pull_request": {
                "number": 42,
                "title": "Fix login",
                "checks": "failing",
                "review": "approved",
            },
            "ticket": {"identifier": "MAIN-12"},
            "sessions": [{"id": "00000000-0000-4000-8000-000000000001", "state": "working"}],
            "active_at": (NOW - 60_000) / 1000,
        })
    );
    // Selected, it states each field, even the ones that repeat.
    let complete = card_json(
        &card,
        None,
        None,
        Some("origin/main"),
        Detail::Complete,
        NOW,
    );
    assert_eq!(complete["branch"], "fix/main-12-login");
    assert_eq!(complete["base"], "origin/main");
    assert_eq!(complete["primary"], false);
    assert_eq!(complete["pull_request"]["state"], "open");
    // Open, what Git has not answered is not claimed either way.
    assert_eq!(complete["pull_request"]["unpushed"], Value::Null);
    assert_eq!(complete["pull_request"]["unpulled"], Value::Null);
    let mut moved = card.clone();
    moved.head_comparison = Some(cagents::work::HeadComparison {
        unpushed: Some(true),
        unpulled: Some(true),
    });
    let moved = card_json(&moved, None, None, Some("origin/main"), Detail::Sparse, NOW);
    assert_eq!(moved["pull_request"]["unpushed"], true);
    assert_eq!(moved["pull_request"]["unpulled"], true);
    assert_eq!(complete["error"], Value::Null);
    // A card named by its worktree names its branch too, and a base
    // other than the project's is given.
    card.key = ItemKey::Worktree("/repo/.worktrees/login".into());
    card.pull_request.as_mut().unwrap().contains_local_head = false;
    card.pull_request.as_mut().unwrap().state = PullRequestState::Merged;
    let value = card_json(&card, None, None, Some("origin/trunk"), Detail::Sparse, NOW);
    assert_eq!(value["card"], "/repo/.worktrees/login");
    assert_eq!(value["branch"], "fix/main-12-login");
    assert_eq!(value["base"], "origin/main");
    assert_eq!(value["pull_request"]["state"], "merged");
    assert_eq!(value["pull_request"]["unpushed"], true);
}

#[test]
fn rows_name_every_fact_a_card_carries() {
    assert_eq!(
        row(&item(), None, None, Some(Path::new("/repo")), NOW),
        [
            "fix/main-12-login (pinned)".to_owned(),
            "repo".into(),
            "1 min ago".into(),
            "+3 -1".into(),
            "4 (1 conflicted)".into(),
            "#42 open, checks fail, approved".into(),
            "MAIN-12".into(),
            "-".into(),
            "1 working".into(),
            ".worktrees/login".into(),
        ]
    );
    // Across projects, a worktree keeps its whole path.
    assert_eq!(
        row(&item(), None, None, None, NOW)[9],
        "/repo/.worktrees/login"
    );
    // A detached worktree is named by that path, in its own cell.
    let mut detached = item();
    detached.key = ItemKey::Worktree("/repo/.worktrees/login".into());
    detached.pinned = false;
    let cells = row(&detached, None, None, Some(Path::new("/repo")), NOW);
    assert_eq!([&cells[0], &cells[9]], ["(detached)", ".worktrees/login"]);
}

#[test]
fn board_human_shows_unpushed_and_unpulled_pull_request_state() {
    use cagents::work::HeadComparison;

    let mut unpushed_open = card("local-ahead", Column::InReview);
    unpushed_open.head_comparison = Some(HeadComparison {
        unpushed: Some(true),
        unpulled: None,
    });
    let mut unpulled_open = card("remote-ahead", Column::InReview);
    unpulled_open.pull_request.as_mut().unwrap().number = 43;
    unpulled_open.head_comparison = Some(HeadComparison {
        unpushed: Some(false),
        unpulled: Some(true),
    });
    let mut diverged = card("diverged", Column::InReview);
    diverged.pull_request.as_mut().unwrap().number = 44;
    diverged.head_comparison = Some(HeadComparison {
        unpushed: Some(true),
        unpulled: Some(true),
    });
    let mut merged_ahead = card("merged-ahead", Column::InReview);
    merged_ahead.pull_request.as_mut().unwrap().number = 45;
    merged_ahead.pull_request.as_mut().unwrap().state = PullRequestState::Merged;
    merged_ahead.pull_request.as_mut().unwrap().checks = None;
    merged_ahead.pull_request.as_mut().unwrap().review = None;
    merged_ahead
        .pull_request
        .as_mut()
        .unwrap()
        .contains_local_head = false;
    let mut merged_clean = card("merged-clean", Column::Landed);
    merged_clean.pull_request.as_mut().unwrap().number = 46;
    merged_clean.pull_request.as_mut().unwrap().state = PullRequestState::Merged;
    merged_clean.pull_request.as_mut().unwrap().checks = None;
    merged_clean.pull_request.as_mut().unwrap().review = None;
    merged_clean
        .pull_request
        .as_mut()
        .unwrap()
        .contains_local_head = true;

    let board = board(
        vec![project("repo")],
        vec![
            unpushed_open,
            unpulled_open,
            diverged,
            merged_ahead,
            merged_clean,
        ],
    );
    let human = board_human(&board, &listing(DEFAULT_LIMIT, false), NOW);
    let line_for = |number: &str| human.lines().find(|line| line.contains(number)).unwrap();
    assert!(
        line_for("#42 ").contains("#42 open, checks fail, approved, unpushed"),
        "{human}"
    );
    assert!(!line_for("#42 ").contains("unpulled"), "{human}");
    assert!(
        line_for("#43 ").contains("#43 open, checks fail, approved, unpulled"),
        "{human}"
    );
    assert!(!line_for("#43 ").contains("unpushed"), "{human}");
    assert!(
        line_for("#44 ").contains("#44 open, checks fail, approved, unpushed, unpulled"),
        "{human}"
    );
    assert!(line_for("#45 ").contains("#45 merged, unpushed"), "{human}");
    assert!(line_for("#46 ").contains("#46 merged"), "{human}");
    assert!(!line_for("#46 ").contains("unpushed"), "{human}");
}

#[test]
fn board_human_fits_twenty_long_worktree_rows_within_width() {
    use cagents::work::HeadComparison;

    let items: Vec<Item> = (0..20)
        .map(|index| {
            let mut entry = card(
                &format!("feat/morning-review-very-long-branch-name-{index:02}"),
                Column::InReview,
            );
            entry.dirty = Some(Dirty {
                paths: 0,
                conflicted: 0,
                newest_modified_at_unix_ms: None,
            });
            entry.worktree = Some(Worktree {
                path: format!("/repo/.worktrees/morning-review-very-long-directory-{index:02}")
                    .into(),
                primary: false,
                locked: false,
                created_at_unix_ms: None,
            });
            let pull_request = entry.pull_request.as_mut().unwrap();
            pull_request.number = 1000 + index;
            pull_request.checks = Some(Checks {
                passed: 3,
                failed: 0,
                pending: 0,
                ..Default::default()
            });
            pull_request.review = None;
            entry.head_comparison = Some(HeadComparison {
                unpushed: Some(true),
                unpulled: None,
            });
            entry
        })
        .collect();
    let board = board(vec![project("repo")], items);

    let human = board_human(&board, &listing(0, false), NOW);
    let table_lines: Vec<&str> = human
        .lines()
        .skip_while(|line| !line.starts_with("CARD"))
        .take_while(|line| !line.starts_with("(project"))
        .collect();
    assert_eq!(table_lines.len(), 21, "{human}");
    assert!(
        table_lines
            .iter()
            .all(|line| unicode_width::UnicodeWidthStr::width(*line) <= 120),
        "{human}"
    );
    for (index, row) in table_lines[1..].iter().enumerate() {
        assert!(
            row.contains(&format!("#{} open, checks pass, unpushed", 1000 + index)),
            "{row}"
        );
        assert!(row.ends_with(&format!("-{index:02}")), "{row}");
    }

    let wide = board_human(
        &board,
        &Listing {
            width: 240,
            ..listing(0, false)
        },
        NOW,
    );
    assert!(!wide.contains('…'), "{wide}");
    assert!(
        wide.contains("feat/morning-review-very-long-branch-name-19"),
        "{wide}"
    );
}

#[test]
fn conflicting_pull_requests_say_so_in_rows_and_json() {
    let mut conflicting = item();
    conflicting.pull_request.as_mut().unwrap().mergeable = Some(false);
    assert_eq!(
        row(&conflicting, None, None, Some(Path::new("/repo")), NOW)[5],
        "#42 open, conflicts, checks fail, approved"
    );
    assert_eq!(
        card_json(
            &conflicting,
            None,
            None,
            Some("origin/main"),
            Detail::Sparse,
            NOW
        )["pull_request"]["conflicts"],
        true
    );
    assert_eq!(
        card_json(
            &conflicting,
            None,
            None,
            Some("origin/main"),
            Detail::Complete,
            NOW
        )["pull_request"]["conflicts"],
        true
    );

    let mut draft = conflicting.clone();
    draft.pull_request.as_mut().unwrap().draft = true;
    assert_eq!(
        row(&draft, None, None, Some(Path::new("/repo")), NOW)[5],
        "#42 draft, conflicts, checks fail, approved"
    );
    assert_eq!(
        card_json(&draft, None, None, Some("origin/main"), Detail::Sparse, NOW)["pull_request"]["conflicts"],
        true
    );

    // Clean or unknown open pull requests omit conflicts in sparse JSON;
    // complete JSON reports false when clean and null while unknown.
    for (mergeable, complete_expected) in [(Some(true), json!(false)), (None, Value::Null)] {
        let mut clean = item();
        clean.pull_request.as_mut().unwrap().mergeable = mergeable;
        assert_eq!(
            row(&clean, None, None, Some(Path::new("/repo")), NOW)[5],
            "#42 open, checks fail, approved"
        );
        assert_eq!(
            card_json(&clean, None, None, Some("origin/main"), Detail::Sparse, NOW)["pull_request"]
                .get("conflicts"),
            None
        );
        assert_eq!(
            card_json(
                &clean,
                None,
                None,
                Some("origin/main"),
                Detail::Complete,
                NOW
            )["pull_request"]["conflicts"],
            complete_expected
        );
    }

    // Closed or merged pull requests never report active merge conflicts.
    for (state, label) in [
        (PullRequestState::Closed, "closed"),
        (PullRequestState::Merged, "merged"),
    ] {
        let mut finished = conflicting.clone();
        finished.pull_request.as_mut().unwrap().state = state;
        assert_eq!(
            row(&finished, None, None, Some(Path::new("/repo")), NOW)[5],
            format!("#42 {label}, checks fail, approved")
        );
        assert_eq!(
            card_json(
                &finished,
                None,
                None,
                Some("origin/main"),
                Detail::Sparse,
                NOW
            )["pull_request"]
                .get("conflicts"),
            None
        );
        assert_eq!(
            card_json(
                &finished,
                None,
                None,
                Some("origin/main"),
                Detail::Complete,
                NOW
            )["pull_request"]["conflicts"],
            false
        );
    }
}

#[test]
fn a_cards_sessions_are_counted_busiest_first() {
    use cagents::agent::ActivityState::{
        Background, Idle, LeftRunning, Scheduled, Unknown, Waiting, Working,
    };
    let session = |state| Session {
        id: cagents::model::TerminalId::new(),
        provider: Some(cagents::agent::Provider::Claude),
        title: None,
        state,
        background: None,
        standing: None,
    };
    assert_eq!(sessions(&[]), "-");
    assert_eq!(
        sessions(&[
            session(Idle),
            session(Working),
            session(Idle),
            session(Unknown),
            session(Waiting),
            session(Background),
            session(Working),
            session(Scheduled),
            session(LeftRunning),
        ]),
        "2 working, 1 waiting, 1 background, 1 left running, 1 scheduled, 2 idle, 1 unknown"
    );
}

/// What the daemon knows of a session comes before what its provider last
/// said, in the words of `cagents ls`.
#[test]
fn a_cards_sessions_are_counted_by_what_they_really_do() {
    use cagents::agent::{
        ActivityState::{self, Idle, Unknown, Working},
        standing::{Failure, Standing},
    };
    let session = |state: ActivityState, standing| Session {
        id: cagents::model::TerminalId::new(),
        provider: Some(cagents::agent::Provider::Claude),
        title: None,
        state,
        background: None,
        standing: Some(standing),
    };
    let mut card = item();
    card.sessions = vec![
        session(Idle, Standing::Idle),
        session(Idle, Standing::Starting),
        session(Idle, Standing::Failed(Failure::CutOff)),
        session(Working, Standing::Limited),
        session(Working, Standing::Stopping),
        session(Unknown, Standing::NotConnected),
        // It was tried again between the two reads.
        session(Working, Standing::Failed(Failure::Failed)),
    ];
    assert_eq!(
        sessions(&card.sessions),
        "1 working, 1 stopping, 1 starting, 1 cut off, 1 limited, 1 idle, 1 unknown"
    );
    let rows = card_json(&card, None, None, None, Detail::Sparse, NOW);
    let states = rows["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["state"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        states,
        [
            "idle", "starting", "cut_off", "limited", "stopping", "unknown", "working"
        ]
    );
}

/// #5706: a terminal with no observed agent has no state, so a card
/// counts it as a shell rather than as a session running unseen.
#[test]
fn a_cards_shells_are_counted_apart_from_its_agents() {
    use cagents::agent::ActivityState::{Unknown, Working};
    let session = |provider, state| Session {
        id: cagents::model::TerminalId::new(),
        provider,
        title: None,
        state,
        background: None,
        standing: None,
    };
    let shell = || session(None, Unknown);
    let claude = Some(cagents::agent::Provider::Claude);
    assert_eq!(sessions(&[shell()]), "1 shell");
    assert_eq!(
        sessions(&[
            shell(),
            session(claude, Working),
            shell(),
            session(claude, Unknown)
        ]),
        "1 working, 1 unknown, 2 shells"
    );
    let mut card = item();
    card.sessions = vec![shell(), session(claude, Unknown)];
    let [shell, agent] = [0, 1].map(|index| card.sessions[index].id);
    assert_eq!(
        card_json(&card, None, None, None, Detail::Sparse, NOW)["sessions"],
        json!([{"id": shell}, {"id": agent, "state": "unknown"}])
    );
    assert_eq!(
        card_json(&card, None, None, None, Detail::Complete, NOW)["sessions"],
        json!([{"id": shell, "state": null}, {"id": agent, "state": "unknown"}])
    );
}

#[test]
fn boards_group_by_column_and_report_what_could_not_be_read() {
    let mut stale = item();
    stale.column = Column::Stale;
    stale.key = ItemKey::Branch("old".into());
    stale.branch = Some("old".into());
    let mut repo = project("repo");
    repo.forge = Forge::Unavailable {
        reason: "gh is not\ninstalled".into(),
    };
    let mut board = board(vec![repo], vec![item(), stale]);
    board.linear_unavailable = Some("Add a Linear key".into());
    let human = board_human(&board, &listing(DEFAULT_LIMIT, false), NOW);
    let active = human.find("ACTIVE (1)").unwrap();
    let stale = human.find("STALE (1)").unwrap();
    assert!(active < stale);
    assert!(
        human.ends_with(
            "repo: GitHub is unavailable: gh is not installed\n\
                 Linear tickets could not be looked up: Add a Linear key\n\
                 (project repo at /repo)\n\
                 hint: `cagents work show CARD` shows one and who worked on it"
        ),
        "{human}"
    );
    let empty = Board {
        items: Vec::new(),
        projects: Vec::new(),
        linear_unavailable: None,
        ..board
    };
    assert_eq!(
        board_human(&empty, &listing(DEFAULT_LIMIT, false), NOW),
        "No cards"
    );
    let landed = Listing {
        column: Some(Column::Landed),
        ..listing(DEFAULT_LIMIT, false)
    };
    assert_eq!(board_human(&empty, &landed, NOW), "No cards in Landed");
    // An empty board of one project says which.
    let scoped = Board {
        projects: vec![project("repo")],
        ..empty
    };
    assert_eq!(
        board_human(&scoped, &listing(DEFAULT_LIMIT, true), NOW),
        "No cards in project repo\nhint: `cagents work --all` lists every project"
    );
}

#[test]
fn one_projects_board_names_it_once_and_drops_columns_no_card_has() {
    let single = board(vec![project("repo")], vec![card("a", Column::Active)]);
    let human = board_human(&single, &listing(DEFAULT_LIMIT, true), NOW);
    let header = human.lines().nth(1).unwrap();
    assert_eq!(
        header.split_whitespace().collect::<Vec<_>>(),
        [
            "CARD", "ACTIVITY", "BASE", "CHANGES", "PULL", "REQUEST", "SESSIONS"
        ],
        "{human}"
    );
    assert!(
        human.ends_with(
            "\n(project repo at /repo)\n\
                 hint: `cagents work show CARD` shows one and who worked on it; \
                 `cagents work --all` lists every project"
        ),
        "{human}"
    );

    let mut other = card("b", Column::Stale);
    other.project = "/other/.git".into();
    other.project_name = "other".into();
    let both = board(
        vec![project("repo"), project("other")],
        vec![card("a", Column::Active), other],
    );
    let mut both = both;
    both.items[0].worktree = item().worktree;
    let human = board_human(&both, &listing(DEFAULT_LIMIT, false), NOW);
    // Every section keeps the same columns, so they read as one table.
    let headers: Vec<&str> = human
        .lines()
        .filter(|line| line.starts_with("CARD"))
        .collect();
    assert_eq!(headers.len(), 2);
    assert_eq!(headers[0], headers[1]);
    assert!(headers[0].contains("PROJECT"), "{human}");
    // With no one root to be relative to, a worktree is shown in full.
    assert!(human.contains(" /repo/.worktrees/login\n"), "{human}");
    assert!(!human.contains("(project"), "{human}");
    assert!(
        human.ends_with(
            "\nhint: `cagents work show CARD --project PROJECT` shows one and who worked on it"
        ),
        "{human}"
    );

    // A listing of every project names the card's project to remove it.
    both.items[1].column = Column::Landed;
    let all = Listing {
        all: true,
        ..listing(DEFAULT_LIMIT, false)
    };
    assert!(
        board_human(&both, &all, NOW).ends_with(
            "shows one and who worked on it; \
                 `cagents work rm CARD --project PROJECT --dry-run` \
                 shows what removing a landed worktree loses"
        ),
        "{human}"
    );
}

#[test]
fn a_listing_shows_the_newest_cards_of_each_column_and_how_to_see_the_rest() {
    let items = (0..12)
        .map(|index| card(&format!("work-{index}"), Column::InProgress))
        .chain([card("done", Column::Landed)])
        .collect();
    let board = board(vec![project("repo")], items);
    let human = board_human(&board, &listing(DEFAULT_LIMIT, true), NOW);
    assert!(human.contains("STARTED (10 of 12)\n"), "{human}");
    assert!(human.contains("\nwork-9 "), "{human}");
    assert!(!human.contains("work-10"), "{human}");
    assert!(human.contains("LANDED (1)\n"), "{human}");
    assert!(
        human.ends_with(
            "hint: `cagents work --column in-progress --limit 0` lists the rest; \
                 `cagents work show CARD` shows one and who worked on it; \
                 `cagents work --all` lists every project; \
                 `cagents work rm CARD --dry-run` shows what removing a landed worktree loses"
        ),
        "{human}"
    );

    // Several can be judged together, whichever of them are shown.
    let mut several = board.clone();
    several.items.push(card("done-too", Column::Landed));
    for item in &mut several.items {
        item.worktree = Some(Worktree {
            path: format!("/repo/.worktrees/{}", item.label()).into(),
            primary: false,
            locked: false,
            created_at_unix_ms: None,
        });
    }
    assert!(
        board_human(&several, &listing(1, true), NOW).ends_with(
            "`cagents work rm --landed --dry-run` shows which landed worktrees can all go"
        )
    );

    let all = board_human(&board, &listing(0, false), NOW);
    assert!(all.contains("STARTED (12)\n"), "{all}");
    assert!(all.contains("work-11"), "{all}");

    let cards = listing(2, false).select(&board.items);
    assert_eq!(
        cards
            .visible
            .into_iter()
            .map(Item::label)
            .collect::<Vec<_>>(),
        ["work-0", "work-1", "done"]
    );
    assert_eq!(cards.omitted, [(Column::InProgress, 10)].into());
    let all_cards = listing(0, false).select(&board.items);
    assert_eq!(all_cards.visible.len(), board.items.len());
    assert!(all_cards.omitted.is_empty());
}

/// The card of the worktree this shell is in is listed however old, so
/// an agent always finds its own branch.
#[test]
fn a_listing_keeps_the_card_of_the_current_worktree() {
    let mut items: Vec<Item> = (0..12)
        .map(|index| {
            let mut card = card(&format!("work-{index}"), Column::InProgress);
            card.worktree = Some(Worktree {
                path: format!("/repo/.worktrees/{index}").into(),
                primary: false,
                locked: false,
                created_at_unix_ms: None,
            });
            card
        })
        .collect();
    let mut primary = card("main", Column::InProgress);
    primary.worktree = Some(Worktree {
        path: "/repo".into(),
        primary: true,
        locked: false,
        created_at_unix_ms: None,
    });
    items.insert(3, primary);
    let board = board(vec![project("repo")], items);
    // The innermost worktree holding the directory is the current one,
    // not the primary checkout the linked worktrees sit inside.
    let current = current_worktree(&board.items, Path::new("/repo/.worktrees/11/src"));
    assert_eq!(current.as_deref(), Some(Path::new("/repo/.worktrees/11")));
    let inside = Listing {
        current: current.as_deref(),
        ..listing(DEFAULT_LIMIT, true)
    };
    let human = board_human(&board, &inside, NOW);
    assert!(human.contains("STARTED (11 of 13)\n"), "{human}");
    assert!(human.contains("\nwork-11 "), "{human}");
    assert!(!human.contains("work-10 "), "{human}");
    let limited = Listing { limit: 3, ..inside }.select(&board.items);
    assert_eq!(
        limited
            .visible
            .into_iter()
            .map(Item::label)
            .collect::<Vec<_>>(),
        ["work-0", "work-1", "work-2", "work-11"]
    );
}

#[test]
fn work_listing_formats_agree_on_interleaved_cards_and_omissions() {
    let mut skipped = card("active-older", Column::Active);
    skipped.error = Some("git index unreadable".into());
    let current_path = Path::new("/repo/.worktrees/current");
    let mut current = card("review-current", Column::InReview);
    current.worktree = Some(Worktree {
        path: current_path.into(),
        primary: false,
        locked: false,
        created_at_unix_ms: None,
    });
    let board = board(
        vec![project("repo")],
        vec![
            card("review-new", Column::InReview),
            card("active-new", Column::Active),
            skipped,
            card("review-older", Column::InReview),
            current,
        ],
    );
    let listing = Listing {
        current: Some(current_path),
        ..listing(1, false)
    };
    let json = board_json(&board, &Scope::All, &listing, &["card".into()], NOW);
    assert_eq!(
        json,
        json!({
            "cards": [
                {"card": "review-new"},
                {"card": "active-new"},
                {"card": "review-current"},
            ],
            "omitted": {"active": 1, "in_review": 1},
        }),
    );

    let human = board_human(&board, &listing, NOW);
    let visible: Vec<_> = human
        .lines()
        .filter_map(|line| line.split_once(' ').map(|(first, _)| first))
        .filter(|first| matches!(*first, "active-new" | "review-new" | "review-current"))
        .collect();
    assert_eq!(visible, ["active-new", "review-new", "review-current"]);
    assert!(human.contains("ACTIVE (1 of 2)\n"), "{human}");
    assert!(human.contains("IN REVIEW (2 of 3)\n"), "{human}");
    assert!(!human.contains("\nreview-older "), "{human}");
    assert!(!human.contains("\nactive-older "), "{human}");
    assert!(
        human.contains("active-older: its changes could not be read: git index unreadable"),
        "{human}"
    );
    assert!(
        human.contains("cagents work --column COLUMN --limit 0"),
        "{human}"
    );
}

/// Whoever pushed a card's pull request is named beside the sessions in its
/// worktree, which need not include them.
#[test]
fn a_listing_names_the_session_that_holds_each_card() {
    use cagents::work::holders::Held;
    let ids = [
        "1a2b3c4d-5000-4000-8000-000000000001",
        "1a2b3c4d-6000-4000-8000-000000000002",
    ];
    let board = board(
        vec![project("repo")],
        ["login", "search", "docs"]
            .map(|branch| card(branch, Column::Active))
            .to_vec(),
    );
    let holders = Holders {
        cards: board
            .items
            .iter()
            .zip(ids)
            .map(|(item, id)| Held {
                project: item.project.clone(),
                key: item.key.clone(),
                holder: holders::tests::holder(id),
            })
            .collect(),
        reading: true,
        sent_back: Vec::new(),
    };
    let held = Listing {
        holders: &holders,
        ..listing(DEFAULT_LIMIT, false)
    };
    let human = board_human(&board, &held, NOW);
    let holder = human.lines().nth(1).unwrap().find("HOLDER").unwrap();
    let cells: Vec<&str> = human
        .lines()
        .skip(2)
        .take(3)
        .map(|line| &line[holder..])
        .collect();
    // As many characters as tell every holder listed apart.
    assert!(
        cells[0].starts_with("1a2b3c4d-5 idle, warm  1 working"),
        "{human}"
    );
    assert!(cells[1].starts_with("1a2b3c4d-6 idle, warm  "), "{human}");
    assert!(cells[2].starts_with("-  "), "{human}");
    assert!(
        human.contains("still reading what earlier chats did"),
        "{human}"
    );
    let json = board_json(&board, &Scope::All, &held, &[], NOW);
    assert_eq!(json["reading_holders"], true);
    assert_eq!(json["cards"][0]["holder"]["id"], ids[0]);
    assert_eq!(json["cards"][2].get("holder"), None);
    let selected = board_json(&board, &Scope::All, &held, &["holder".into()], NOW);
    assert_eq!(selected["cards"][2], json!({ "holder": null }));
    // No holder may only mean that nobody has read of one yet.
    assert_eq!(selected["reading_holders"], true);
    let without = board_json(&board, &Scope::All, &held, &["card".into()], NOW);
    assert_eq!(without.get("reading_holders"), None);

    let unavailable = Listing {
        holders_unavailable: Some("the daemon\ntook too long"),
        ..listing(DEFAULT_LIMIT, false)
    };
    let human = board_human(&board, &unavailable, NOW);
    assert!(!human.contains("HOLDER"), "{human}");
    assert!(
        human.contains("Who holds each card could not be looked up: the daemon took too long"),
        "{human}"
    );
    assert_eq!(
        board_json(&board, &Scope::All, &unavailable, &[], NOW)["holders_unavailable"],
        "the daemon\ntook too long"
    );
    assert_eq!(
        board_json(&board, &Scope::All, &unavailable, &["holder".into()], NOW)["holders_unavailable"],
        "the daemon\ntook too long"
    );
}

/// What became of a pull request's problems is said beside it, in the text and
/// in the JSON, and only there.
#[test]
fn a_listing_says_which_problems_went_back_or_need_the_user() {
    use cagents::work::holders::{SendBack, SentBack};
    let mut items = ["login", "search"]
        .map(|branch| card(branch, Column::InReview))
        .to_vec();
    for (item, number) in items.iter_mut().zip([7, 8]) {
        item.pull_request.as_mut().unwrap().number = number;
    }
    let board = board(vec![project("repo")], items);
    let holders = Holders {
        sent_back: vec![SentBack {
            project: board.items[0].project.clone(),
            number: 7,
            state: SendBack::Fails {
                check: "test".into(),
                tries: 2,
            },
        }],
        ..Holders::default()
    };
    let told = Listing {
        holders: &holders,
        ..listing(DEFAULT_LIMIT, false)
    };
    let label = "Needs you: `test` still fails after two tries";
    let human = board_human(&board, &told, NOW);
    let of = |number: &str| human.lines().find(|line| line.contains(number)).unwrap();
    assert!(of("#7 ").contains(label), "{human}");
    assert!(!of("#8 ").contains("Needs you"), "{human}");

    let json = board_json(&board, &Scope::All, &told, &[], NOW);
    assert_eq!(
        json["cards"][0]["sent_back"],
        json!({"label": label, "needs_you": true})
    );
    assert_eq!(json["cards"][1].get("sent_back"), None);
    let selected = board_json(&board, &Scope::All, &told, &["sent_back".into()], NOW);
    assert_eq!(selected["cards"][1], json!({ "sent_back": null }));
    // `--fields` takes every name a card reports.
    for field in json["cards"][0].as_object().unwrap().keys() {
        assert!(FIELDS.contains(&field.as_str()), "{field}");
    }
}

/// The listing's own options carry into its hints: the device, the
/// project and the column.
#[test]
fn hints_extend_the_command_that_listed_the_board() {
    let items = (0..12)
        .map(|index| card(&format!("work-{index}"), Column::InProgress))
        .chain([card("done", Column::Landed)])
        .collect();
    let board = board(vec![project("repo")], items);
    let named = Listing {
        program: "cagents --device fw16",
        project: Some("my repo"),
        column: Some(Column::InProgress),
        ..listing(DEFAULT_LIMIT, false)
    };
    let mut filtered = board.clone();
    filtered
        .items
        .retain(|item| item.column == Column::InProgress);
    assert!(board_human(&filtered, &named, NOW).ends_with(
        "hint: `cagents --device fw16 work --project 'my repo' --column in-progress --limit 0` \
                 lists the rest; \
                 `cagents --device fw16 work show CARD --project 'my repo'` \
                 shows one and who worked on it"
    ));
    let named = Listing {
        column: None,
        ..named
    };
    assert!(board_human(&board, &named, NOW).ends_with(
        "`cagents --device fw16 work rm CARD --project 'my repo' --dry-run` \
                 shows what removing a landed worktree loses"
    ));
}

#[test]
fn unplaced_board_hints_name_the_project_where_follow_ups_need_it() {
    let landed_card = |project: &cagents::work::Project, branch: &str| {
        let mut item = card(branch, Column::Landed);
        item.project = project.repository.clone();
        item.project_name = project.name.clone();
        item.worktree = Some(Worktree {
            path: project
                .root
                .as_deref()
                .unwrap_or(project.repository.as_path())
                .join(".worktrees")
                .join(branch),
            primary: false,
            locked: false,
            created_at_unix_ms: None,
        });
        item
    };

    // Outside a project with only one open project, `work show` works without
    // `--project`, but `work rm --landed` refuses to run unscoped.
    let spaced = project("my repo");
    let one_project = board(
        vec![spaced.clone()],
        vec![
            landed_card(&spaced, "done-1"),
            landed_card(&spaced, "done-2"),
        ],
    );
    let human = board_human(&one_project, &listing(DEFAULT_LIMIT, false), NOW);
    assert!(
        human.ends_with(
            "hint: `cagents work show CARD` shows one and who worked on it; \
                 `cagents work rm --landed --project 'my repo' --dry-run` \
                 shows which landed worktrees can all go"
        ),
        "{human}"
    );

    // With `--all`, both `work show` and `work rm --landed` carry `--project`.
    let all = Listing {
        all: true,
        ..listing(DEFAULT_LIMIT, false)
    };
    let human = board_human(&one_project, &all, NOW);
    assert!(
        human.ends_with(
            "hint: `cagents work show CARD --project 'my repo'` shows one and who worked on it; \
                 `cagents work rm --landed --project 'my repo' --dry-run` \
                 shows which landed worktrees can all go"
        ),
        "{human}"
    );

    // Outside a project with multiple open projects where only one has cards,
    // `show`, `rm CARD`, and `rm --landed` all name that project.
    let repo = project("repo");
    let other = project("other");
    let one_landed = board(
        vec![repo.clone(), other.clone()],
        vec![landed_card(&repo, "done-1")],
    );
    let human = board_human(&one_landed, &listing(DEFAULT_LIMIT, false), NOW);
    assert!(
        human.ends_with(
            "hint: `cagents work show CARD --project repo` shows one and who worked on it; \
                 `cagents work rm CARD --project repo --dry-run` \
                 shows what removing a landed worktree loses"
        ),
        "{human}"
    );

    let several_landed = board(
        vec![repo.clone(), other],
        vec![landed_card(&repo, "done-1"), landed_card(&repo, "done-2")],
    );
    let human = board_human(&several_landed, &listing(DEFAULT_LIMIT, false), NOW);
    assert!(
        human.ends_with(
            "hint: `cagents work show CARD --project repo` shows one and who worked on it; \
                 `cagents work rm --landed --project repo --dry-run` \
                 shows which landed worktrees can all go"
        ),
        "{human}"
    );

    // When two open projects share a name, disambiguate with the checkout path,
    // falling back to the repository path when there is no checkout root.
    let mut first = project("repo");
    first.repository = "/a/repo/.git".into();
    first.root = Some("/a/repo".into());
    let mut second = project("Repo");
    second.repository = "/b/repo/.git".into();
    second.root = Some("/b/repo".into());
    let duplicate_names = board(
        vec![first.clone(), second.clone()],
        vec![landed_card(&first, "done-1"), landed_card(&first, "done-2")],
    );
    let human = board_human(&duplicate_names, &listing(DEFAULT_LIMIT, false), NOW);
    assert!(
        human.ends_with(
            "hint: `cagents work show CARD --project /a/repo` shows one and who worked on it; \
                 `cagents work rm --landed --project /a/repo --dry-run` \
                 shows which landed worktrees can all go"
        ),
        "{human}"
    );

    let mut bare_first = first;
    bare_first.root = None;
    let duplicate_bare = board(
        vec![bare_first.clone(), second],
        vec![
            landed_card(&bare_first, "done-1"),
            landed_card(&bare_first, "done-2"),
        ],
    );
    let human = board_human(&duplicate_bare, &listing(DEFAULT_LIMIT, false), NOW);
    assert!(
        human.ends_with(
            "hint: `cagents work show CARD --project /a/repo/.git` shows one and who worked on it; \
                 `cagents work rm --landed --project /a/repo/.git --dry-run` \
                 shows which landed worktrees can all go"
        ),
        "{human}"
    );

    // Project names starting with `-` use `=` so clap does not read a flag,
    // including when shell-quoted for spaces or carried from `--project`.
    for (name, expected_flag) in [
        ("-repo", "--project=-repo"),
        ("-my repo", "--project='-my repo'"),
    ] {
        let dashed = project(name);
        let dashed_board = board(
            vec![dashed.clone()],
            vec![
                landed_card(&dashed, "done-1"),
                landed_card(&dashed, "done-2"),
            ],
        );
        let human = board_human(&dashed_board, &listing(DEFAULT_LIMIT, false), NOW);
        assert!(
            human.ends_with(&format!(
                "hint: `cagents work show CARD` shows one and who worked on it; \
                     `cagents work rm --landed {expected_flag} --dry-run` \
                     shows which landed worktrees can all go"
            )),
            "{human}"
        );

        let mut paged_items: Vec<Item> = (0..12)
            .map(|index| {
                let mut item = card(&format!("work-{index}"), Column::InProgress);
                item.project = dashed.repository.clone();
                item.project_name = dashed.name.clone();
                item
            })
            .collect();
        paged_items.push(landed_card(&dashed, "done-1"));
        paged_items.push(landed_card(&dashed, "done-2"));
        let paged_board = board(vec![dashed], paged_items);
        let explicit = Listing {
            project: Some(name),
            ..listing(DEFAULT_LIMIT, false)
        };
        let human = board_human(&paged_board, &explicit, NOW);
        assert!(
            human.ends_with(&format!(
                "hint: `cagents work {expected_flag} --column in-progress --limit 0` lists the rest; \
                     `cagents work show CARD {expected_flag}` shows one and who worked on it; \
                     `cagents work rm --landed {expected_flag} --dry-run` \
                     shows which landed worktrees can all go"
            )),
            "{human}"
        );
    }
}

/// The current directory is placed as the daemon places a session's: a
/// checkout or linked worktree belongs to its open repository; an open
/// folder, or no open project, widens to every project.
#[test]
fn the_current_directory_selects_the_open_git_project_containing_it() {
    let root = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(root.path()).unwrap();
    let repository = root.join("app/.git");
    std::fs::create_dir_all(repository.join("worktrees/linked")).unwrap();
    std::fs::write(repository.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::create_dir_all(root.join("app/src")).unwrap();
    let linked = root.join("linked");
    std::fs::create_dir_all(linked.join("src")).unwrap();
    std::fs::write(
        linked.join(".git"),
        format!(
            "gitdir: {}\n",
            repository.join("worktrees/linked").display()
        ),
    )
    .unwrap();
    std::fs::write(repository.join("worktrees/linked/commondir"), "../..\n").unwrap();
    let folder = root.join("notes");
    std::fs::create_dir_all(&folder).unwrap();
    let open = |repository: &Path, kind| cagents::workspace_model::ModelProject {
        repository: repository.to_owned(),
        name: "fixture".into(),
        kind,
        ordinal: 0,
    };
    let projects = [
        open(&repository, cagents::model::ProjectKind::Git),
        open(&folder, cagents::model::ProjectKind::Folder),
    ];
    assert_eq!(
        containing(&root.join("app/src"), &projects),
        Some(repository.clone())
    );
    assert_eq!(containing(&linked.join("src"), &projects), Some(repository));
    assert_eq!(containing(&folder, &projects), None);
    assert_eq!(containing(&root, &projects), None);
}

#[test]
fn work_alone_lists_and_takes_the_list_options() {
    let parse = |arguments: &[&str]| {
        Cli::try_parse_from(std::iter::once("cagents").chain(arguments.iter().copied()))
            .and_then(Cli::validated)
    };
    let Ok(Cli {
        command: TopCommand::Work {
            command: None,
            list,
        },
        ..
    }) = parse(&["work", "--column", "in-review", "--limit", "3"])
    else {
        panic!("`cagents work` alone should list");
    };
    assert_eq!(list.column, Some(Column::InReview));
    assert_eq!(list.limit, Some(3));
    assert!(matches!(
        parse(&["work", "ls", "--all"]),
        Ok(Cli {
            command: TopCommand::Work {
                command: Some(WorkCommand::List(WorkListArgs { all: true, .. })),
                ..
            },
            ..
        })
    ));
    assert!(parse(&["work", "--all", "rm", "x"]).is_err());
    // Global options still combine with a subcommand.
    assert!(matches!(
        parse(&["work", "--json", "rm", "x", "--dry-run"]),
        Ok(Cli {
            global: GlobalOptions { json: true, .. },
            command: TopCommand::Work {
                command: Some(WorkCommand::Rm(_)),
                ..
            },
            ..
        })
    ));
    assert!(parse(&["work", "--all", "--project", "x"]).is_err());
}

#[test]
fn work_show_takes_one_pull_request_or_card() {
    let parse = |arguments: &[&str]| {
        Cli::try_parse_from(["cagents", "work"].iter().chain(arguments)).and_then(Cli::validated)
    };
    let Ok(Cli {
        command:
            TopCommand::Work {
                command:
                    Some(WorkCommand::Show {
                        subject,
                        project,
                        limit,
                    }),
                ..
            },
        ..
    }) = parse(&["show", "#7", "--project", "app"])
    else {
        panic!("a pull request should be shown");
    };
    assert_eq!(subject, "#7");
    assert_eq!(project, Some("app".into()));
    assert_eq!(limit, None);
    let Ok(Cli {
        command:
            TopCommand::Work {
                command: Some(WorkCommand::Show { limit, .. }),
                ..
            },
        ..
    }) = parse(&["show", "7", "--limit", "0"])
    else {
        panic!("`work show --limit` should parse");
    };
    assert_eq!(limit, Some(0));
    // An unquoted `#7` never arrives, as a shell reads it as a comment, so
    // the refusal says what does.
    let error = parse(&["show"]).unwrap_err().to_string();
    assert!(error.contains("<NUMBER|URL|BRANCH|PATH>"), "{error}");
    assert!(parse(&["--all", "show", "7"]).is_err());
}

/// A detached card is named by the path a listing shows, which a
/// quoted `~` must not break.
#[test]
fn a_card_named_by_a_home_relative_path_is_sent_whole() {
    let home = tempfile::tempdir().unwrap();
    let home = std::fs::canonicalize(home.path()).unwrap();
    std::fs::create_dir_all(home.join("linked")).unwrap();
    std::fs::write(home.join("linked/.git"), "gitdir: elsewhere\n").unwrap();
    assert_eq!(
        item_in("~/linked".into(), Some(&home), true),
        home.join("linked").to_string_lossy()
    );
    // A branch, or a path only the daemon can place, is sent as given.
    assert_eq!(item_in("fix/login".into(), Some(&home), true), "fix/login");
    assert_eq!(item_in("~/absent".into(), Some(&home), true), "~/absent");
    std::fs::create_dir_all(home.join("placeholder/.git")).unwrap();
    assert_eq!(
        item_in("~/placeholder".into(), Some(&home), true),
        "~/placeholder"
    );
    assert_eq!(
        item_in(".worktrees/linked".into(), Some(&home), true),
        ".worktrees/linked"
    );
}

#[test]
fn remote_card_paths_are_expanded_without_opening_local_checkouts() {
    let fixture = tempfile::tempdir().unwrap();
    let checkout = fixture.path().join("checkout");
    let alias = fixture.path().join("alias");
    std::fs::create_dir(&checkout).unwrap();
    std::fs::write(checkout.join(".git"), "gitdir: elsewhere\n").unwrap();
    std::os::unix::fs::symlink(&checkout, &alias).unwrap();

    let target = alias.to_str().unwrap();
    assert_eq!(item_in(target.into(), None, false), target);
    assert_eq!(
        item_in("~/alias".into(), Some(fixture.path()), false),
        target
    );
    assert_eq!(
        item_in("~//alias".into(), Some(fixture.path()), false),
        target
    );
    assert_eq!(
        item_in(target.into(), None, true),
        checkout.canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(item_in("fix/login".into(), None, false), "fix/login");
}

#[test]
fn a_removal_says_where_its_snapshot_can_be_restored() {
    const SNAPSHOT: &str = "refs/cagents/snapshots/1";
    let removed = |project: &str| Removed {
        project: project.into(),
        path: "/repo/.worktrees/login".into(),
        snapshot: Some(cagents::worktree_content::Snapshot {
            refname: SNAPSHOT.into(),
            oid: "0123456789abcdef0123456789abcdef01234567".into(),
        }),
        deleted_branch: None,
        branch_error: None,
    };
    let unsaved = Verdict::Unsaved {
        uncommitted: true,
        unreachable: false,
        beyond_snapshot: false,
    };
    for (verdict, held) in [
        (unsaved, "Unsaved work is"),
        (Verdict::Landed, "Commits it had moved away from are"),
    ] {
        let restore = format!(
            "Removed /repo/.worktrees/login\n\
             {held} in {SNAPSHOT}; bring the worktree back with `{} work restore 1`",
            super::super::format::program()
        );
        assert_eq!(removed_human(&removed("/repo/.git"), &verdict), restore);
    }
}

/// The plan names the open candidates filed from the worktree it would remove,
/// and says nothing where there are none.
#[test]
fn a_removal_plan_names_the_open_candidates_of_its_worktree() {
    use cagents::{
        candidates::{Candidate, CandidateId, State},
        worktree_content::{Inspection, Verdict},
    };
    let plan = RemovalPlan {
        project: "/repo/.git".into(),
        project_name: "repo".into(),
        item: "login".into(),
        inspection: Inspection {
            path: "/repo/.worktrees/login".into(),
            branch: Some("login".into()),
            head: Some("0123456789abcdef0123456789abcdef01234567".into()),
            verdict: Verdict::CommitsKept,
            landed_in: None,
            staged: 0,
            modified: 0,
            untracked: 0,
            untracked_bytes: 0,
            filtered: Vec::new(),
            nested: Vec::new(),
            ignored: Vec::new(),
            ignored_total: 0,
            token: Some("token".into()),
        },
        merged_pull_request: None,
    };
    let candidate = |title: &str, worktree: &str| Candidate {
        id: CandidateId::new_v4(),
        title: title.into(),
        description: String::new(),
        project: "/repo/.git".into(),
        worktree: worktree.into(),
        branch: "login".into(),
        base_branch: "refs/heads/main".into(),
        author: None,
        created_ms: NOW,
        updated_ms: NOW,
        state: State::Open,
        channel: None,
        last_viewed_ms: None,
        worktree_gone: false,
        session_ended: false,
    };
    let open = vec![
        candidate("Fix the login", "/repo/.worktrees/login"),
        candidate("Elsewhere", "/repo/.worktrees/login-2"),
    ];
    let titles = filed_from(open, &plan.inspection.path);
    let described = plan_human(&plan, &titles);
    assert!(
        described.contains("The candidate “Fix the login” is still open in this worktree."),
        "{described}"
    );
    assert!(!plan_human(&plan, &[]).contains("candidate"));
}

#[test]
fn non_utf8_card_json_preserves_the_action_identifier_and_escaped_label() {
    let mut invalid = card(r"legacy-\xFF", Column::InProgress);
    invalid.key = ItemKey::Branch(":6c65676163792dff".into());
    let literal = card("legacy-\u{fffd}", Column::InProgress);
    let raw = card_json(&invalid, None, None, None, Detail::Sparse, NOW);
    let text = card_json(&literal, None, None, None, Detail::Sparse, NOW);
    assert_eq!(raw["card"], "branch::6c65676163792dff");
    assert_eq!(raw["branch"], r"legacy-\xFF");
    assert_ne!(raw["card"], text["card"]);
    assert_ne!(raw["branch"], text["branch"]);
    assert_eq!(row(&invalid, None, None, None, 0)[0], r"legacy-\xFF");
}

/// #7377: a project with many snapshots lists a page of them, newest
/// first, each on one line, and says how to list the rest; scripts still
/// get them all unless they ask for fewer.
#[test]
fn many_snapshots_list_in_a_bounded_page() {
    let snapshots: Vec<SavedSnapshot> = (0..60u64)
        .map(|index| SavedSnapshot {
            project: "/home/person/notes/.git".into(),
            project_name: "notes".into(),
            refname: format!("stash@{{{index}}}"),
            oid: "0123456789ab".into(),
            created_at_unix_ms: Some(1_800_000_000_000 - index * 60_000),
            subject: format!(
                "WIP on fix/{index}: 0123456789ab a commit message that goes on and on \
                     about what it changed and why it had to"
            ),
            worktree: Some(format!("/home/person/notes/.worktrees/fix-{index}").into()),
        })
        .collect();
    let output = snapshots_output(
        snapshots.clone(),
        None,
        "cagents work snapshots --project notes",
        super::super::budget::LINE_WIDTH,
        1_800_000_000_000,
    );
    let lines: Vec<&str> = output.human.lines().collect();
    assert_eq!(lines.len(), 1 + 20 + 2, "{}", output.human);
    assert!(lines[1].starts_with("stash@{0} "), "{}", output.human);
    assert!(
        lines
            .iter()
            .all(|line| unicode_width::UnicodeWidthStr::width(*line) <= 120
                || line.starts_with("hint: "))
    );
    assert_eq!(lines[21], "+40 more snapshots");
    assert_eq!(
        lines[22],
        "hint: `cagents work snapshots --project notes --limit 0` lists them all"
    );
    assert_eq!(output.data["snapshots"].as_array().unwrap().len(), 60);
    assert_eq!(output.data["snapshots"][59]["refname"], "stash@{59}");
    assert!(output.data.get("omitted").is_none());

    let output = snapshots_output(
        snapshots,
        Some(5),
        "cagents work snapshots",
        super::super::budget::LINE_WIDTH,
        0,
    );
    assert_eq!(output.data["snapshots"].as_array().unwrap().len(), 5);
    assert_eq!(output.data["snapshots"][0]["refname"], "stash@{0}");
    assert_eq!(output.data["omitted"], 55);
}

fn init_setup_repo(root: &Path) -> (PathBuf, PathBuf) {
    let primary = root.join("repo");
    std::fs::create_dir_all(&primary).unwrap();
    let run_git = |cwd: &Path, args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run_git(&primary, &["init", "-b", "main"]);
    run_git(&primary, &["config", "user.name", "Test"]);
    run_git(&primary, &["config", "user.email", "test@example.com"]);
    std::fs::write(primary.join(".gitignore"), ".env\n").unwrap();
    std::fs::write(primary.join("README.md"), "hello\n").unwrap();
    run_git(&primary, &["add", ".gitignore", "README.md"]);
    run_git(&primary, &["commit", "-m", "initial"]);
    let linked = root.join("linked");
    run_git(
        &primary,
        &[
            "worktree",
            "add",
            "-b",
            "feat/setup",
            linked.to_str().unwrap(),
        ],
    );
    (primary, linked)
}

fn local_user_context() -> ServiceRequestContext {
    ServiceRequestContext {
        authority: Authority::default(),
        person_in_shell: Some(false),
    }
}

fn hosted_agent_context() -> ServiceRequestContext {
    ServiceRequestContext {
        authority: Authority::session("test-token".into()),
        person_in_shell: Some(false),
    }
}

#[test]
fn work_setup_cli_shows_trusts_and_prepares_worktree_config() {
    let tmp = tempfile::tempdir().unwrap();
    let canonical_root = std::fs::canonicalize(tmp.path()).unwrap();
    let (primary, linked) = init_setup_repo(&canonical_root);
    let user = local_user_context();
    let hosted = hosted_agent_context();

    // Without .cagents/worktree.toml, show reports configured = false.
    let empty = execute_with_context(
        WorkCommand::Setup {
            command: WorkSetupCommand::Show {
                project: Some(linked.clone()),
            },
        },
        &user,
    )
    .unwrap();
    assert_eq!(empty.data["configured"], false);

    // Add a config with both copy pattern and setup command.
    std::fs::create_dir_all(primary.join(".cagents")).unwrap();
    std::fs::write(
        primary.join(".cagents/worktree.toml"),
        "copy = [\".env\"]\nsetup = \"echo ready\"\n",
    )
    .unwrap();
    std::fs::write(primary.join(".env"), "SECRET=1\n").unwrap();

    let shown = execute_with_context(
        WorkCommand::Setup {
            command: WorkSetupCommand::Show {
                project: Some(linked.clone()),
            },
        },
        &user,
    )
    .unwrap();
    assert_eq!(shown.data["configured"], true);
    assert_eq!(shown.data["requires_trust"], true);
    assert_eq!(shown.data["trusted"], false);
    let fingerprint = shown.data["plan"]["fingerprint"]
        .as_str()
        .unwrap()
        .to_owned();

    // Before trust, prepare copies `.env` but gives no command.
    let untrusted = execute_with_context(
        WorkCommand::Setup {
            command: WorkSetupCommand::Prepare {
                worktree: linked.clone(),
                project: None,
                skip: false,
            },
        },
        &user,
    )
    .unwrap();
    assert_eq!(untrusted.data["prepared"]["trust_required"], true);
    assert!(untrusted.data["prepared"]["command"].is_null());
    assert!(!untrusted.human.contains("echo ready"));
    assert!(untrusted.human.contains("cagents work setup trust"));
    std::fs::remove_file(linked.join(".env")).unwrap();

    // An agent's approval is the daemon's to allow and record: this command
    // asks it with the exact plan, and records nothing itself either way.
    let trust = || WorkSetupCommand::Trust {
        project: Some(primary.clone()),
        fingerprint: Some(fingerprint.clone()),
    };
    let still_untrusted = || {
        let shown = execute_with_context(
            WorkCommand::Setup {
                command: WorkSetupCommand::Show {
                    project: Some(primary.clone()),
                },
            },
            &user,
        )
        .unwrap();
        assert_eq!(shown.data["trusted"], false);
    };
    let refused = setup_with(trust(), &hosted, |_| {
        Err(AppError::new("protocol", "its approvals are limited"))
    })
    .err()
    .unwrap();
    assert_eq!(refused.message, "its approvals are limited");
    still_untrusted();
    let approved = setup_with(trust(), &hosted, |request| {
        let TrustRequest::Trust {
            primary: asked,
            plan,
        } = request
        else {
            panic!("expected an approval");
        };
        assert_eq!(asked, &primary);
        assert_eq!(plan.fingerprint, fingerprint);
        Ok(TrustReply::Trusted)
    })
    .unwrap();
    assert_eq!(approved.data["trusted"], true);
    still_untrusted();

    // Mismatched fingerprint is refused.
    let wrong_fp = match execute_with_context(
        WorkCommand::Setup {
            command: WorkSetupCommand::Trust {
                project: Some(primary.clone()),
                fingerprint: Some("0000".into()),
            },
        },
        &user,
    ) {
        Err(error) => error,
        Ok(_) => panic!("fingerprint mismatch must be refused"),
    };
    assert_eq!(wrong_fp.kind, "work_setup_config_changed");

    // Explicit user trust with exact fingerprint succeeds.
    let trusted = execute_with_context(
        WorkCommand::Setup {
            command: WorkSetupCommand::Trust {
                project: Some(linked.clone()),
                fingerprint: Some(fingerprint.clone()),
            },
        },
        &user,
    )
    .unwrap();
    assert_eq!(trusted.data["trusted"], true);

    // Prepare now copies `.env` and returns the prepared command without executing it.
    let prepared = execute_with_context(
        WorkCommand::Setup {
            command: WorkSetupCommand::Prepare {
                worktree: linked.clone(),
                project: None,
                skip: false,
            },
        },
        &user,
    )
    .unwrap();
    assert_eq!(prepared.data["configured"], true);
    assert_eq!(prepared.data["prepared"]["skipped"], false);
    assert_eq!(
        std::fs::read_to_string(linked.join(".env")).unwrap(),
        "SECRET=1\n"
    );
    assert!(
        prepared.data["prepared"]["command"]
            .as_str()
            .unwrap()
            .contains("echo ready")
    );

    // --skip short-circuits cleanly.
    let skipped = execute_with_context(
        WorkCommand::Setup {
            command: WorkSetupCommand::Prepare {
                worktree: linked,
                project: None,
                skip: true,
            },
        },
        &user,
    )
    .unwrap();
    assert_eq!(skipped.data["prepared"]["skipped"], true);
}

#[test]
fn work_setup_run_enforces_trust_executes_recipe_and_preserves_worktree_on_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let canonical_root = std::fs::canonicalize(tmp.path()).unwrap();
    let (primary, linked) = init_setup_repo(&canonical_root);
    let user = local_user_context();

    std::fs::create_dir_all(primary.join(".cagents")).unwrap();
    std::fs::write(
        primary.join(".cagents/worktree.toml"),
        "copy = [\".env\"]\nsetup = [\"printf '%s' ok > setup-ran.txt\", \"echo ran-ok\"]\n",
    )
    .unwrap();
    std::fs::write(primary.join(".env"), "TOKEN=abc\n").unwrap();

    // Untrusted run must be refused without executing commands.
    let untrusted = match execute_with_context(
        WorkCommand::Setup {
            command: WorkSetupCommand::Run {
                worktree: linked.clone(),
                project: None,
                skip: false,
            },
        },
        &user,
    ) {
        Err(error) => error,
        Ok(_) => panic!("run must refuse untrusted setup"),
    };
    assert_eq!(untrusted.kind, "work_setup_trust_required");
    assert!(!linked.join("setup-ran.txt").exists());
    assert!(!linked.join(".env").exists());

    // --skip short-circuits even before execution.
    let skipped = execute_with_context(
        WorkCommand::Setup {
            command: WorkSetupCommand::Run {
                worktree: linked.clone(),
                project: None,
                skip: true,
            },
        },
        &user,
    )
    .unwrap();
    assert_eq!(skipped.data["executed"], false);
    assert_eq!(skipped.data["prepared"]["skipped"], true);

    // Trust and run end-to-end.
    execute_with_context(
        WorkCommand::Setup {
            command: WorkSetupCommand::Trust {
                project: Some(primary.clone()),
                fingerprint: None,
            },
        },
        &user,
    )
    .unwrap();

    let ran = execute_with_context(
        WorkCommand::Setup {
            command: WorkSetupCommand::Run {
                worktree: linked.clone(),
                project: None,
                skip: false,
            },
        },
        &user,
    )
    .unwrap();
    assert_eq!(ran.data["executed"], true);
    assert_eq!(ran.data["exit_code"], 0);
    assert_eq!(
        std::fs::read_to_string(linked.join(".env")).unwrap(),
        "TOKEN=abc\n"
    );
    assert_eq!(
        std::fs::read_to_string(linked.join("setup-ran.txt")).unwrap(),
        "ok"
    );
    assert!(ran.data["stdout"].as_str().unwrap().contains("ran-ok"));

    // A failing command returns work_setup_failed and preserves the worktree and copies.
    std::fs::write(
        primary.join(".cagents/worktree.toml"),
        "copy = [\".env\"]\nsetup = \"seq 1 30; echo boom >&2; exit 7\"\n",
    )
    .unwrap();
    execute_with_context(
        WorkCommand::Setup {
            command: WorkSetupCommand::Trust {
                project: Some(primary.clone()),
                fingerprint: None,
            },
        },
        &user,
    )
    .unwrap();
    let failed = match execute_with_context(
        WorkCommand::Setup {
            command: WorkSetupCommand::Run {
                worktree: linked.clone(),
                project: None,
                skip: false,
            },
        },
        &user,
    ) {
        Err(error) => error,
        Ok(_) => panic!("failing setup command must return error"),
    };
    assert_eq!(failed.kind, "work_setup_failed");
    assert!(failed.message.ends_with("\n29\n30\nstderr:\nboom"));
    assert!(
        failed
            .message
            .contains("\nstdout, its last 20 lines:\n11\n")
    );
    let details = failed.details.as_ref().unwrap();
    assert_eq!(details["exit_code"], 7);
    assert_eq!(details["stderr"], "boom\n");
    assert!(details["stdout"].as_str().unwrap().starts_with("1\n2\n"));
    assert!(linked.join(".env").exists());

    // Untrust revokes recorded trust, is idempotent, and blocks subsequent runs.
    // For an agent it asks the daemon, and changes nothing itself.
    let scoped = hosted_agent_context();
    let untrust = || WorkSetupCommand::Untrust {
        project: Some(primary.clone()),
    };
    let refused = setup_with(untrust(), &scoped, |_| {
        Err(AppError::new("protocol", "its approvals are limited"))
    })
    .err()
    .unwrap();
    assert_eq!(refused.message, "its approvals are limited");
    let asked = setup_with(untrust(), &scoped, |request| {
        assert_eq!(
            request,
            &TrustRequest::Untrust {
                primary: primary.clone()
            }
        );
        Ok(TrustReply::Untrusted { revoked: true })
    })
    .unwrap();
    assert_eq!(asked.data["revoked"], json!(true));

    let revoked = execute_with_context(
        WorkCommand::Setup {
            command: WorkSetupCommand::Untrust {
                project: Some(primary.clone()),
            },
        },
        &user,
    )
    .unwrap();
    assert_eq!(revoked.command, "work.setup.untrust");
    assert_eq!(revoked.data["revoked"], json!(true));
    assert_eq!(revoked.data["trusted"], json!(false));

    let again = execute_with_context(
        WorkCommand::Setup {
            command: WorkSetupCommand::Untrust {
                project: Some(primary.clone()),
            },
        },
        &user,
    )
    .unwrap();
    assert_eq!(again.data["revoked"], json!(false));

    let shown = execute_with_context(
        WorkCommand::Setup {
            command: WorkSetupCommand::Show {
                project: Some(primary),
            },
        },
        &user,
    )
    .unwrap();
    assert_eq!(shown.data["trusted"], json!(false));
}

#[test]
fn work_setup_init_grammar_and_end_to_end_dry_run_write_and_force() {
    use clap::Parser;
    let parsed = Cli::try_parse_from(["cagents", "work", "setup", "init", "--dry-run", "--force"])
        .expect("parse work setup init");
    let TopCommand::Work {
        command:
            Some(WorkCommand::Setup {
                command:
                    WorkSetupCommand::Init {
                        project,
                        force,
                        dry_run,
                    },
            }),
        ..
    } = parsed.command
    else {
        panic!("expected WorkSetupCommand::Init");
    };
    assert!(project.is_none());
    assert!(force);
    assert!(dry_run);

    let temp = tempfile::tempdir().unwrap();
    let primary = temp.path().join("repo");
    std::fs::create_dir(&primary).unwrap();
    let status = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&primary)
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::write(primary.join("mise.toml"), "[tools]\n").unwrap();
    std::fs::write(primary.join(".env"), "TOKEN=dev\n").unwrap();

    let user = local_user_context();
    let preview = execute_with_context(
        WorkCommand::Setup {
            command: WorkSetupCommand::Init {
                project: Some(primary.clone()),
                force: false,
                dry_run: true,
            },
        },
        &user,
    )
    .unwrap();
    assert_eq!(preview.command, "work.setup.init");
    assert_eq!(preview.data["dry_run"], json!(true));
    assert_eq!(preview.data["written"], json!(false));
    assert_eq!(preview.data["detected"], json!(["dotenv", "mise"]));
    assert!(!primary.join(".cagents/worktree.toml").exists());

    let created = execute_with_context(
        WorkCommand::Setup {
            command: WorkSetupCommand::Init {
                project: Some(primary.clone()),
                force: false,
                dry_run: false,
            },
        },
        &user,
    )
    .unwrap();
    assert_eq!(created.data["written"], json!(true));
    assert!(primary.join(".cagents/worktree.toml").exists());

    let conflict = execute_with_context(
        WorkCommand::Setup {
            command: WorkSetupCommand::Init {
                project: Some(primary.clone()),
                force: false,
                dry_run: false,
            },
        },
        &user,
    );
    assert!(conflict.is_err());

    let overwritten = execute_with_context(
        WorkCommand::Setup {
            command: WorkSetupCommand::Init {
                project: Some(primary.clone()),
                force: true,
                dry_run: false,
            },
        },
        &user,
    )
    .unwrap();
    assert_eq!(overwritten.data["written"], json!(true));

    let shown = execute_with_context(
        WorkCommand::Setup {
            command: WorkSetupCommand::Show {
                project: Some(primary),
            },
        },
        &user,
    )
    .unwrap();
    assert_eq!(shown.data["configured"], json!(true));
    assert_eq!(shown.data["requires_trust"], json!(true));
    assert_eq!(shown.data["trusted"], json!(false));
}

#[test]
fn work_rm_plan_blockers_matches_active_agents_rule_and_respects_ownership() {
    use cagents::{
        agent::{ActivityState, Provider},
        agent_execution::{
            Agent, Lineage, Origin, Placement, Spec, State, Surface as AgentSurface, Target,
            directory::{
                Delegation, Directory, Entry, Owner, Relation, Scope as DirScope, Surface,
            },
        },
        model::{AgentId, TerminalExit},
    };

    let worktree = PathBuf::from("/repo/.worktrees/feat-metrics-export");
    let sibling = PathBuf::from("/repo/.worktrees/feat-metrics-export-2");
    let primary = PathBuf::from("/repo");

    let chat_id: TerminalId = "7584e428-1111-4000-8000-000000000001".parse().unwrap();
    let metrics_agent_id: AgentId = "99998888-1111-4000-8000-000000000001".parse().unwrap();
    let other_chat_id: TerminalId = "22223333-1111-4000-8000-000000000002".parse().unwrap();
    let shell_id: TerminalId = "a1b2c3d4-1111-4000-8000-000000000003".parse().unwrap();
    let visitor_id: TerminalId = "b2c3d4e5-1111-4000-8000-000000000004".parse().unwrap();
    let exited_id: TerminalId = "eeeeffff-1111-4000-8000-000000000005".parse().unwrap();
    let active_unbound_id: AgentId = "c3d4e5f6-1111-4000-8000-000000000006".parse().unwrap();
    let auto_agent_id: AgentId = "d4e5f6a7-1111-4000-8000-000000000007".parse().unwrap();
    let closed_agent_id: AgentId = "f6a7b8c9-1111-4000-8000-000000000008".parse().unwrap();
    let finished_unbound_id: AgentId = "11112222-1111-4000-8000-000000000009".parse().unwrap();
    let failed_unbound_id: AgentId = "33334444-1111-4000-8000-000000000010".parse().unwrap();
    let cancelled_unbound_id: AgentId = "55556666-1111-4000-8000-000000000011".parse().unwrap();
    let interrupted_unbound_id: AgentId = "77778888-1111-4000-8000-000000000012".parse().unwrap();

    let directory = Directory {
        caller: None,
        scope: DirScope::All,
        sessions: vec![
            Entry {
                id: chat_id,
                surface: Surface::Chat,
                provider: Some(Provider::Claude),
                title: Some("Metrics export".into()),
                channel: None,
                view_scope: None,
                channel_repository: None,
                lineage_channel: None,
                state: ActivityState::Working,
                directory: Some(worktree.clone()),
                worktree: Some(worktree.clone()),
                project: Some(primary.clone()),
                project_name: Some("repo".into()),
                delegation: Some(Delegation {
                    agent: metrics_agent_id,
                    owner: Owner::User,
                    run: None,
                    run_state: None,
                }),
                relation: Relation::Child,
                lineage: Lineage(chat_id),
            },
            Entry {
                id: other_chat_id,
                surface: Surface::Chat,
                provider: Some(Provider::Claude),
                title: Some("Sibling work".into()),
                channel: None,
                view_scope: None,
                channel_repository: None,
                lineage_channel: None,
                state: ActivityState::Idle,
                directory: Some(sibling.clone()),
                worktree: Some(sibling),
                project: Some(primary.clone()),
                project_name: Some("repo".into()),
                delegation: None,
                relation: Relation::Peer,
                lineage: Lineage(other_chat_id),
            },
        ],
    };

    let shell = TerminalDescriptor::relaunchable(
        shell_id,
        LaunchRecipe::shell(worktree.join("sub")).unwrap(),
        None,
    );
    let visitor = TerminalDescriptor::relaunchable(
        visitor_id,
        LaunchRecipe::shell(primary.clone()).unwrap(),
        None,
    );
    let mut exited = TerminalDescriptor::relaunchable(
        exited_id,
        LaunchRecipe::shell(worktree.clone()).unwrap(),
        None,
    );
    exited.session.continuity = TerminalContinuity::Exited {
        last_exit: TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };

    let make_agent = |id: AgentId, name: Option<&str>, origin: Origin, closed: bool| Agent {
        name: name.map(str::to_owned),
        id,
        origin,
        spec: Spec {
            provider: Provider::Claude,
            account: None,
            target: Target {
                repository: primary.clone(),
                directory: worktree.clone(),
                placement: None,
            },
            surface: AgentSurface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        },
        placement: Placement::Channel(ChannelId::new()),
        session: None,
        console: None,
        created_ms: 0,
        closed,
    };
    let agents = vec![
        make_agent(metrics_agent_id, Some("metrics"), Origin::User, false),
        make_agent(active_unbound_id, Some("export"), Origin::User, false),
        make_agent(
            auto_agent_id,
            Some("nightly"),
            Origin::Automation {
                id: uuid::Uuid::new_v4(),
            },
            false,
        ),
        make_agent(closed_agent_id, Some("done"), Origin::User, true),
        // Unbound open agents with terminal run states must NOT block preview.
        make_agent(finished_unbound_id, Some("finished"), Origin::User, false),
        make_agent(failed_unbound_id, Some("failed"), Origin::User, false),
        make_agent(cancelled_unbound_id, Some("cancelled"), Origin::User, false),
        make_agent(
            interrupted_unbound_id,
            Some("interrupted"),
            Origin::User,
            false,
        ),
    ];
    let agent_states = BTreeMap::from([
        (metrics_agent_id, State::Running),
        (active_unbound_id, State::Accepted),
        (auto_agent_id, State::Waiting),
        (finished_unbound_id, State::Succeeded),
        (failed_unbound_id, State::Failed),
        (cancelled_unbound_id, State::Cancelled),
        (interrupted_unbound_id, State::Interrupted),
    ]);

    let board_sessions = vec![
        Session {
            id: chat_id,
            provider: Some(Provider::Claude),
            title: Some("Metrics export".into()),
            state: ActivityState::Working,
            background: None,
            standing: None,
        },
        Session {
            id: visitor_id,
            provider: None,
            title: None,
            state: ActivityState::Unknown,
            background: None,
            standing: None,
        },
    ];

    let blockers = collect_plan_blockers(
        &worktree,
        BlockerCaller::User,
        Some(&directory),
        &[shell, visitor, exited],
        &agents,
        &agent_states,
        &board_sessions,
        "cagents",
    );
    assert_eq!(
        blockers,
        vec![
            PlanBlocker {
                kind: "chat",
                id: "7584e428".into(),
                name: Some("metrics".into()),
                owner: "you".into(),
                close_command: Some("cagents agent close 99998888".into()),
                ownership: BlockerOwnership::OwnedAgent {
                    close_command: "cagents agent close 99998888".into(),
                },
            },
            PlanBlocker {
                kind: "terminal",
                id: "a1b2c3d4".into(),
                name: None,
                owner: "person".into(),
                close_command: None,
                ownership: BlockerOwnership::Person,
            },
            PlanBlocker {
                kind: "terminal",
                id: "b2c3d4e5".into(),
                name: None,
                owner: "person".into(),
                close_command: None,
                ownership: BlockerOwnership::Person,
            },
            PlanBlocker {
                kind: "agent",
                id: "c3d4e5f6".into(),
                name: Some("export".into()),
                owner: "you".into(),
                close_command: Some("cagents agent close c3d4e5f6".into()),
                ownership: BlockerOwnership::OwnedAgent {
                    close_command: "cagents agent close c3d4e5f6".into(),
                },
            },
            PlanBlocker {
                kind: "automation",
                id: "d4e5f6a7".into(),
                name: Some("nightly".into()),
                owner: "automation".into(),
                close_command: None,
                ownership: BlockerOwnership::Automation,
            },
        ]
    );

    // An open agent with a bound session still blocks removal even after its
    // run succeeded (matching `a.session_id IS NOT NULL` in `active_agents()`),
    // while an unbound open agent with a terminal run does not.
    let bound_id: AgentId = "abababab-1111-4000-8000-000000000013".parse().unwrap();
    let mut bound_agent = make_agent(bound_id, Some("bound"), Origin::User, false);
    bound_agent.session = Some(cagents::agent_execution::HostedSession::Terminal(
        TerminalDescriptor::relaunchable(
            TerminalId::new(),
            LaunchRecipe::shell(worktree.clone()).unwrap(),
            None,
        )
        .session,
    ));
    let terminal_states = BTreeMap::from([
        (bound_id, State::Succeeded),
        (finished_unbound_id, State::Succeeded),
    ]);
    assert!(agent_is_active(&bound_agent, &terminal_states));
    assert!(!agent_is_active(
        &make_agent(finished_unbound_id, Some("finished"), Origin::User, false),
        &terminal_states
    ));
}

#[test]
fn work_rm_close_commands_are_emitted_only_for_caller_owned_agents() {
    use cagents::{
        agent::{ActivityState, Provider},
        agent_execution::{
            Agent, Lineage, Origin, Placement, Spec, State, Surface as AgentSurface, Target,
            directory::{
                Delegation, Directory, Entry, Owner, Relation, Scope as DirScope, Surface,
            },
        },
        model::AgentId,
    };

    let worktree = PathBuf::from("/repo/.worktrees/feat-auth");
    let primary = PathBuf::from("/repo");

    let caller_id: TerminalId = "10000000-1111-4000-8000-000000000001".parse().unwrap();
    let other_parent_id: TerminalId = "20000000-1111-4000-8000-000000000002".parse().unwrap();
    let own_child_session: TerminalId = "30000000-1111-4000-8000-000000000003".parse().unwrap();
    let own_child_agent: AgentId = "31111111-1111-4000-8000-000000000003".parse().unwrap();
    let other_child_session: TerminalId = "40000000-1111-4000-8000-000000000004".parse().unwrap();
    let other_child_agent: AgentId = "41111111-1111-4000-8000-000000000004".parse().unwrap();
    let person_chat_id: TerminalId = "50000000-1111-4000-8000-000000000005".parse().unwrap();
    let user_agent_session: TerminalId = "60000000-1111-4000-8000-000000000006".parse().unwrap();
    let user_agent_id: AgentId = "61111111-1111-4000-8000-000000000006".parse().unwrap();

    let make_entry =
        |id: TerminalId, title: &str, delegation: Option<Delegation>, relation: Relation| Entry {
            id,
            surface: Surface::Chat,
            provider: Some(Provider::Claude),
            title: Some(title.into()),
            channel: None,
            view_scope: None,
            channel_repository: None,
            lineage_channel: None,
            state: ActivityState::Working,
            directory: Some(worktree.clone()),
            worktree: Some(worktree.clone()),
            project: Some(primary.clone()),
            project_name: Some("repo".into()),
            delegation,
            relation,
            lineage: Lineage(id),
        };

    let directory = Directory {
        caller: Some(make_entry(caller_id, "Caller lead", None, Relation::Myself)),
        scope: DirScope::All,
        sessions: vec![
            make_entry(
                own_child_session,
                "Own child",
                Some(Delegation {
                    agent: own_child_agent,
                    owner: Owner::Session(Lineage(caller_id)),
                    run: None,
                    run_state: Some(State::Running),
                }),
                Relation::Child,
            ),
            make_entry(
                other_child_session,
                "Other child",
                Some(Delegation {
                    agent: other_child_agent,
                    owner: Owner::Session(Lineage(other_parent_id)),
                    run: None,
                    run_state: Some(State::Running),
                }),
                Relation::Peer,
            ),
            make_entry(person_chat_id, "Person chat", None, Relation::Peer),
            make_entry(
                user_agent_session,
                "User CLI agent",
                Some(Delegation {
                    agent: user_agent_id,
                    owner: Owner::User,
                    run: None,
                    run_state: Some(State::Running),
                }),
                Relation::Peer,
            ),
        ],
    };

    let make_agent = |id: AgentId, name: &str, origin: Origin| Agent {
        name: Some(name.into()),
        id,
        origin,
        spec: Spec {
            provider: Provider::Claude,
            account: None,
            target: Target {
                repository: primary.clone(),
                directory: worktree.clone(),
                placement: None,
            },
            surface: AgentSurface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        },
        placement: Placement::Channel(ChannelId::new()),
        session: None,
        console: None,
        created_ms: 0,
        closed: false,
    };
    let agents = vec![
        make_agent(
            own_child_agent,
            "own-worker",
            Origin::Child {
                parent: Lineage(caller_id),
            },
        ),
        make_agent(
            other_child_agent,
            "other-worker",
            Origin::Child {
                parent: Lineage(other_parent_id),
            },
        ),
        make_agent(user_agent_id, "user-worker", Origin::User),
    ];
    let agent_states = BTreeMap::from([
        (own_child_agent, State::Running),
        (other_child_agent, State::Running),
        (user_agent_id, State::Running),
    ]);

    let caller = BlockerCaller::Session {
        id: caller_id,
        lineage: Lineage(caller_id),
    };
    let blockers = collect_plan_blockers(
        &worktree,
        caller,
        Some(&directory),
        &[],
        &agents,
        &agent_states,
        &[],
        "cagents",
    );
    assert_eq!(blockers.len(), 5);

    // 1. Caller itself: no close command.
    assert_eq!(blockers[0].id, "10000000");
    assert_eq!(blockers[0].close_command, None);
    assert_eq!(blockers[0].ownership, BlockerOwnership::SelfSession);
    let self_line = format_plan_blocker(&blockers[0]);
    assert!(self_line.contains("your own session"), "{self_line}");
    assert!(!self_line.contains("close with"), "{self_line}");

    // 2. Caller's own child agent: gets `cagents agent close`.
    assert_eq!(blockers[1].id, "30000000");
    assert_eq!(
        blockers[1].close_command.as_deref(),
        Some("cagents agent close 31111111")
    );
    let own_line = format_plan_blocker(&blockers[1]);
    assert!(
        own_line.contains("close with `cagents agent close 31111111`"),
        "{own_line}"
    );

    // 3. Another session's child agent: no close command; names owner session.
    assert_eq!(blockers[2].id, "40000000");
    assert_eq!(blockers[2].close_command, None);
    let other_line = format_plan_blocker(&blockers[2]);
    assert!(
        other_line.contains("belongs to session 20000000"),
        "{other_line}"
    );
    assert!(other_line.contains("ask them"), "{other_line}");
    assert!(!other_line.contains("close with"), "{other_line}");

    // 4. The person's own chat: no close command; says belongs to the person.
    assert_eq!(blockers[3].id, "50000000");
    assert_eq!(blockers[3].close_command, None);
    let person_line = format_plan_blocker(&blockers[3]);
    assert!(
        person_line.contains("belongs to the person"),
        "{person_line}"
    );
    assert!(person_line.contains("ask them"), "{person_line}");
    assert!(!person_line.contains("close with"), "{person_line}");

    // 5. The person's CLI-started agent (when caller is a session): no close command.
    assert_eq!(blockers[4].id, "60000000");
    assert_eq!(blockers[4].close_command, None);
    let user_agent_line = format_plan_blocker(&blockers[4]);
    assert!(
        user_agent_line.contains("belongs to the person"),
        "{user_agent_line}"
    );
    assert!(!user_agent_line.contains("close with"), "{user_agent_line}");

    // Mixed refusal must never tell an agent to close everything.
    let refusal = blockers_refusal(&blockers);
    assert!(!refusal.contains("Close"), "{refusal}");
    assert!(refusal.contains("ask its owners"), "{refusal}");

    // Unknown caller emits NO close commands even for agents.
    let unknown_blockers = collect_plan_blockers(
        &worktree,
        BlockerCaller::Unknown,
        Some(&directory),
        &[],
        &agents,
        &agent_states,
        &[],
        "cagents",
    );
    assert!(
        unknown_blockers
            .iter()
            .all(|blocker| blocker.close_command.is_none()),
        "unknown caller must never get close commands: {unknown_blockers:?}"
    );
}

#[test]
fn work_rm_preview_and_dry_run_warn_on_blockers_and_incomplete_reads() {
    let plan = RemovalPlan {
        project: "/repo/.git".into(),
        project_name: "repo".into(),
        item: "feat/metrics-export".into(),
        inspection: cagents::worktree_content::Inspection {
            path: "/repo/.worktrees/feat-metrics-export".into(),
            branch: Some("feat/metrics-export".into()),
            head: Some("0123456789abcdef0123456789abcdef01234567".into()),
            verdict: Verdict::CommitsKept,
            landed_in: None,
            staged: 0,
            modified: 0,
            untracked: 0,
            untracked_bytes: 0,
            filtered: Vec::new(),
            nested: Vec::new(),
            ignored: Vec::new(),
            ignored_total: 0,
            token: Some("tok-1".into()),
        },
        merged_pull_request: None,
    };
    let blocker = PlanBlocker {
        kind: "chat",
        id: "7584e428".into(),
        name: Some("metrics".into()),
        owner: "you".into(),
        close_command: Some("cagents agent close 99998888".into()),
        ownership: BlockerOwnership::OwnedAgent {
            close_command: "cagents agent close 99998888".into(),
        },
    };
    let base_args = |dry_run: bool, yes: bool| RemoveArgs {
        item: Some("feat/metrics-export".into()),
        landed: false,
        project: None,
        snapshot: false,
        discard: false,
        delete_branch: false,
        dry_run,
        fetch: false,
        token: None,
        yes,
    };

    let complete_blockers = PlanBlockers {
        blockers: vec![blocker.clone()],
        incomplete: false,
    };

    // Without --yes: refuses and names the blocking chat instead of telling
    // the user to pass --yes.
    let preview = match decide_removal(&plan, &complete_blockers, &base_args(false, false), None) {
        Err(error) => error,
        Ok(_) => panic!("blocked preview must be refused"),
    };
    assert_eq!(preview.kind, "work_removal_refused");
    assert!(
        preview.message.contains("chat 7584e428 (metrics)"),
        "{}",
        preview.message
    );
    assert!(
        preview.message.contains("`cagents agent close 99998888`"),
        "{}",
        preview.message
    );
    assert!(
        !preview.message.contains("Pass --yes"),
        "{}",
        preview.message
    );
    assert!(
        !preview.message.contains("may be incomplete"),
        "{}",
        preview.message
    );

    // With --dry-run: succeeds and includes the blocking chat in both human
    // text and structured JSON.
    let PlanDecision::DryRun(dry_run) =
        decide_removal(&plan, &complete_blockers, &base_args(true, false), None).unwrap()
    else {
        panic!("expected DryRun outcome");
    };
    assert!(
        dry_run.human.contains("chat 7584e428 (metrics)"),
        "{}",
        dry_run.human
    );
    assert!(
        dry_run.human.contains("`cagents agent close 99998888`"),
        "{}",
        dry_run.human
    );
    assert_eq!(dry_run.data["blockers"][0]["id"], "7584e428");
    assert_eq!(dry_run.data["blockers"][0]["name"], "metrics");
    assert!(dry_run.data.get("blockers_incomplete").is_none());

    // Failed auxiliary read with partial blockers warns that the list may be incomplete.
    let partial_blockers = PlanBlockers {
        blockers: vec![blocker],
        incomplete: true,
    };
    let PlanDecision::DryRun(partial_dry_run) =
        decide_removal(&plan, &partial_blockers, &base_args(true, false), None).unwrap()
    else {
        panic!("expected DryRun outcome");
    };
    assert!(
        partial_dry_run.human.contains("may be incomplete"),
        "{}",
        partial_dry_run.human
    );
    assert_eq!(partial_dry_run.data["blockers_incomplete"], json!(true));
    let partial_preview =
        match decide_removal(&plan, &partial_blockers, &base_args(false, false), None) {
            Err(error) => error,
            Ok(_) => panic!("partial blocked preview must be refused"),
        };
    assert!(
        partial_preview.message.contains("may be incomplete"),
        "{}",
        partial_preview.message
    );

    // Failed auxiliary read with no blockers still warns that running sessions may exist.
    let empty_incomplete = PlanBlockers {
        blockers: Vec::new(),
        incomplete: true,
    };
    let PlanDecision::DryRun(empty_dry_run) =
        decide_removal(&plan, &empty_incomplete, &base_args(true, false), None).unwrap()
    else {
        panic!("expected DryRun outcome");
    };
    assert!(
        empty_dry_run
            .human
            .contains("Could not read all running sessions from the daemon"),
        "{}",
        empty_dry_run.human
    );
    assert_eq!(empty_dry_run.data["blockers_incomplete"], json!(true));
    let empty_preview =
        match decide_removal(&plan, &empty_incomplete, &base_args(false, false), None) {
            Err(error) => error,
            Ok(_) => panic!("unconfirmed preview must require --yes"),
        };
    assert_eq!(empty_preview.kind, "work_removal_unconfirmed");
    assert!(
        empty_preview
            .message
            .contains("Could not read all running sessions from the daemon"),
        "{}",
        empty_preview.message
    );

    let no_blockers = PlanBlockers::default();

    // With --dry-run from inside the worktree: warns about the current shell.
    let PlanDecision::DryRun(inside) = decide_removal(
        &plan,
        &no_blockers,
        &base_args(true, false),
        Some(Path::new("/repo/.worktrees/feat-metrics-export/src")),
    )
    .unwrap() else {
        panic!("expected DryRun outcome");
    };
    assert!(
        inside
            .human
            .contains("This shell is inside the worktree; leave it before removing."),
        "{}",
        inside.human
    );

    // Without blockers: unconfirmed still prompts for --yes, and --yes proceeds.
    let unconfirmed = match decide_removal(&plan, &no_blockers, &base_args(false, false), None) {
        Err(error) => error,
        Ok(_) => panic!("unconfirmed removal must require --yes"),
    };
    assert_eq!(unconfirmed.kind, "work_removal_unconfirmed");
    assert!(
        unconfirmed
            .message
            .contains("Pass --yes to remove it, or --dry-run to only see this plan"),
        "{}",
        unconfirmed.message
    );
    let PlanDecision::Proceed { keep, token } =
        decide_removal(&plan, &no_blockers, &base_args(false, true), None).unwrap()
    else {
        panic!("confirmed unblocked removal must proceed");
    };
    assert_eq!((keep, token), (Keep::Nothing, "tok-1".to_owned()));
}

#[test]
fn classify_directory_distinguishes_git_projects_open_folders_and_folder_only_workspaces() {
    let root = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(root.path()).unwrap();
    let repository = root.join("app/.git");
    std::fs::create_dir_all(&repository).unwrap();
    std::fs::write(repository.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::create_dir_all(root.join("app/src")).unwrap();
    let notes = root.join("notes");
    let docs = root.join("docs");
    std::fs::create_dir_all(notes.join("drafts")).unwrap();
    std::fs::create_dir_all(&docs).unwrap();
    let open = |path: &Path, name: &str, kind| cagents::workspace_model::ModelProject {
        repository: path.to_owned(),
        name: name.into(),
        kind,
        ordinal: 0,
    };

    let mixed = [
        open(&repository, "app", cagents::model::ProjectKind::Git),
        open(&notes, "notes", cagents::model::ProjectKind::Folder),
    ];
    assert_eq!(
        classify_directory(&root.join("app/src"), &mixed),
        CurrentScope::Git(repository)
    );
    assert_eq!(
        classify_directory(&notes.join("drafts"), &mixed),
        CurrentScope::Folder("notes".into())
    );
    assert_eq!(classify_directory(&root, &mixed), CurrentScope::Unplaced);

    let single_folder = [open(&notes, "notes", cagents::model::ProjectKind::Folder)];
    assert_eq!(
        classify_directory(&notes, &single_folder),
        CurrentScope::Folder("notes".into())
    );
    assert_eq!(
        classify_directory(&root, &single_folder),
        CurrentScope::Folder("notes".into())
    );

    let two_folders = [
        open(&notes, "notes", cagents::model::ProjectKind::Folder),
        open(&docs, "docs", cagents::model::ProjectKind::Folder),
    ];
    assert_eq!(
        classify_directory(&notes, &two_folders),
        CurrentScope::Folder("notes".into())
    );
    assert_eq!(
        classify_directory(&root, &two_folders),
        CurrentScope::OnlyFolders
    );

    assert_eq!(classify_directory(&root, &[]), CurrentScope::Unplaced);
}

#[test]
fn board_human_explains_non_git_folder_projects_without_breaking_git_empty_states() {
    let empty_workspace = board(Vec::new(), Vec::new());
    let in_folder = Listing {
        non_git: NonGitContext::Folder("notes"),
        ..listing(DEFAULT_LIMIT, false)
    };
    assert_eq!(
        board_human(&empty_workspace, &in_folder, NOW),
        "Project notes is not a Git repository, so it has no work board."
    );
    // Even with --column, a non-Git folder with no Git projects explains why.
    let in_folder_column = Listing {
        column: Some(Column::Active),
        non_git: NonGitContext::Folder("notes"),
        ..listing(DEFAULT_LIMIT, false)
    };
    assert_eq!(
        board_human(&empty_workspace, &in_folder_column, NOW),
        "Project notes is not a Git repository, so it has no work board."
    );
    // Folder names are sanitized like Git project names.
    let multiline_folder = Listing {
        non_git: NonGitContext::Folder("notes\nnext"),
        ..listing(DEFAULT_LIMIT, false)
    };
    assert_eq!(
        board_human(&empty_workspace, &multiline_folder, NOW),
        "Project notes next is not a Git repository, so it has no work board."
    );

    // When other Git projects exist (and are empty), include the --all hint.
    let empty_git = board(vec![project("repo")], Vec::new());
    assert_eq!(
        board_human(&empty_git, &in_folder, NOW),
        "Project notes is not a Git repository, so it has no work board.\n\
         hint: `cagents work --all` lists every project"
    );

    // When another Git project has cards, keep widening and note why the folder has none.
    let populated_git = board(
        vec![project("repo")],
        vec![card("feat/login", Column::Active)],
    );
    let widened = board_human(&populated_git, &in_folder, NOW);
    assert!(widened.contains("ACTIVE (1)"), "{widened}");
    assert!(
        widened.contains(
            "Project notes is not a Git repository, so it has no work board; showing other open projects."
        ),
        "{widened}"
    );
    assert!(widened.contains("(project repo at /repo)"), "{widened}");

    // Multiple open plain folders and zero Git projects say so clearly.
    let only_folders = Listing {
        non_git: NonGitContext::OnlyFolders,
        ..listing(DEFAULT_LIMIT, false)
    };
    assert_eq!(
        board_human(&empty_workspace, &only_folders, NOW),
        "None of the open projects are Git repositories, so there is no work board."
    );

    // JSON output stays backwards-compatible regardless of NonGitContext.
    assert_eq!(
        board_json(&empty_workspace, &Scope::All, &in_folder, &[], NOW),
        board_json(
            &empty_workspace,
            &Scope::All,
            &listing(DEFAULT_LIMIT, false),
            &[],
            NOW
        )
    );
}

use super::super::holders::tests::holder;
use super::*;
use cagents::{
    agent::Provider,
    agent_execution::{Lineage, directory::UsageLimit},
    work::{
        CheckOutcome, Column, PullRequestState, Relation, Review,
        show::{Place, PullRequest},
    },
};

const NOW: u64 = 1_800_000_000_000;
const HOUR: u64 = 60 * 60 * 1_000;
const HOLDER: &str = "1a2b3c4d-0000-4000-8000-000000000001";
const REVIEWER: &str = "5e6f7a8b-0000-4000-8000-000000000002";

/// An open pull request that an idle session pushed to, and that another,
/// which is at work, reviewed.
fn login() -> Shown {
    Shown {
        project: Some(Place {
            repository: "/work/app/.git".into(),
            name: "app".into(),
            root: Some("/work/app".into()),
        }),
        branch: Some("fix/login".into()),
        worktree: Some("/work/app/.worktrees/login".into()),
        column: Some(Column::InReview),
        pull_request: Some(PullRequest {
            title: Some("Fix the login page".into()),
            url: Some("https://github.com/acme/app/pull/7".into()),
            state: Some(PullRequestState::Open),
            checks: Some(CheckOutcome::Passing),
            review: Some(Review::Required),
            ..PullRequest::numbered(7)
        }),
        holder: Some(holder(HOLDER)),
        others: vec![Contributor {
            provider: Some(Provider::Codex),
            title: Some("Review the login fix".into()),
            state: Standing::Working,
            cache: None,
            relation: Relation::Reviewed,
            last_at_unix_ms: NOW - 2 * HOUR,
            ..holder(REVIEWER)
        }],
        ..Shown::default()
    }
}

fn text_with(shown: &Shown, mergeable: Option<bool>) -> String {
    show_human(
        shown,
        mergeable,
        "cagents",
        "cagents work show 7 --limit 0",
        120,
        None,
        NOW,
    )
}

fn text(shown: &Shown) -> String {
    text_with(shown, None)
}

/// The holder's cell in the CONTEXT column.
fn holder_context(shown: &Shown) -> String {
    let text = text(shown);
    let (header, row) = text
        .lines()
        .zip(text.lines().skip(1))
        .find(|(header, _)| header.starts_with("SESSION"))
        .expect("a table of sessions");
    row[header.find("CONTEXT").unwrap()..].to_owned()
}

#[test]
fn a_pull_request_is_shown_with_its_holder_and_who_else_touched_it() {
    assert_eq!(
        text(&login()),
        "\
#7 Fix the login page
open, checks pass, review required; fix/login in /work/app/.worktrees/login
https://github.com/acme/app/pull/7

SESSION   PROVIDER  STATE    LAST DID           CONTEXT
1a2b3c4d  claude    idle     pushed 1 hr ago    holds it; cache goes cold in 10 min; \"Fix login\"
5e6f7a8b  codex     working  reviewed 2 hr ago  \"Review the login fix\"
hint: `cagents send 1a2b3c4d MESSAGE` messages its holder"
    );
}

#[test]
fn a_holder_says_what_a_message_to_it_would_meet() {
    let held_by = |change: fn(&mut Contributor)| {
        let mut shown = login();
        change(shown.holder.as_mut().unwrap());
        shown
    };
    let cold = held_by(|holder| holder.cache.as_mut().unwrap().requested_at = NOW - 2 * HOUR);
    assert_eq!(
        holder_context(&cold),
        "holds it; cache cold (120k tokens); \"Fix login\""
    );
    let in_a_terminal = held_by(|holder| holder.cache = None);
    assert_eq!(holder_context(&in_a_terminal), "holds it; \"Fix login\"");
    let delegated = held_by(|holder| {
        holder.by_subagent = true;
        holder.state = Standing::Working;
        holder.title = None;
    });
    assert_eq!(holder_context(&delegated), "holds it; through a subagent");

    let limited = text(&held_by(|holder| {
        holder.state = Standing::Limited;
        holder.limit = Some(UsageLimit {
            summary: "Claude weekly limit reached".into(),
            reset: Some("3pm".into()),
            resets_at: Some(((NOW + 2 * HOUR) / 1_000) as i64),
        });
    }));
    assert!(limited.contains("limited, resets in 2 hr"), "{limited}");
    // It answers once its limit lifts.
    assert!(limited.contains("`cagents send 1a2b3c4d"), "{limited}");

    let exited = text(&held_by(|holder| holder.state = Standing::Exited));
    assert!(
        exited.ends_with("hint: `cagents transcript 1a2b3c4d` reads its holder's chat"),
        "{exited}"
    );
    for unreachable in [
        held_by(|holder| holder.state = Standing::Closed),
        held_by(|holder| holder.moved_on = true),
    ] {
        assert!(!text(&unreachable).contains("hint:"), "{unreachable:?}");
    }
    assert_eq!(
        holder_context(&held_by(|holder| holder.moved_on = true)),
        "holds it; has since started another chat; \"Fix login\""
    );
}

#[test]
fn a_session_that_asks_is_told_apart_from_the_others() {
    let mut shown = login();
    shown.asker = shown.holder.as_ref().map(|holder| holder.lineage);
    assert_eq!(holder_context(&shown), "me; holds it; \"Fix login\"");
    assert!(!text(&shown).contains("hint:"), "{}", text(&shown));
    let json = show_json(&shown, None, NOW);
    assert_eq!(json["holder"]["relation"], "me");
    assert_eq!(json["others"][0].get("relation"), None);
}

/// What nobody did, what is still being read and what GitHub did not say are
/// each told, never passed over.
#[test]
fn what_is_not_known_is_said() {
    let unheld = Shown {
        holder: None,
        ..login()
    };
    let text_of = text(&unheld);
    assert!(
        text_of.ends_with(
            "\n\nNo chat or terminal is known to have opened it, pushed to its branch or edited files there."
        ),
        "{text_of}"
    );
    let unknown = Shown {
        others: Vec::new(),
        reading: true,
        forge_error: Some("could not resolve\nhost".into()),
        ..unheld
    };
    assert_eq!(
        text(&unknown),
        "\
#7 Fix the login page
open, checks pass, review required; fix/login in /work/app/.worktrees/login
https://github.com/acme/app/pull/7

No chat or terminal on this computer is known to have worked on it.

The background service is still reading what earlier chats did, so someone may be missing.
GitHub could not be read, so this may be out of date: could not resolve host"
    );
    let json = show_json(&unknown, None, NOW);
    assert_eq!(json["reading_holders"], true);
    assert_eq!(json["forge_error"], "could not resolve\nhost");
    assert_eq!(json.get("holder"), None);
    // GitHub had said what its pull request is, so every name of it is known.
    assert_eq!(json.get("holders_incomplete"), None);

    let undescribed = Shown {
        branch: None,
        worktree: None,
        pull_request: Some(PullRequest::numbered(7)),
        ..unknown
    };
    let text = text(&undescribed);
    assert!(
        text.starts_with(
            "#7\n\nThe lookup of who worked on it was incomplete, and found nobody.\n"
        ),
        "{text}"
    );
    assert!(
        text.ends_with(
            "GitHub could not be read, so someone may be missing: could not resolve host"
        ),
        "{text}"
    );
    assert_eq!(
        show_json(&undescribed, None, NOW)["holders_incomplete"],
        true
    );
    // Who was found may not be who worked on it last.
    let found = Shown {
        holder: login().holder,
        ..undescribed.clone()
    };
    let found = self::text(&found);
    assert!(!found.contains("incomplete"), "{found}");
    assert!(found.contains("so someone may be missing"), "{found}");
    let unseen = self::text(&Shown {
        forge_error: None,
        reading: false,
        ..undescribed
    });
    assert!(
        unseen.ends_with(
            "GitHub shows no pull request #7, whose repository may be renamed or private."
        ),
        "{unseen}"
    );
}

/// An agent in its first turn there is who to ask, though nothing it did is
/// known yet.
#[test]
fn an_agent_in_the_worktree_is_listed_as_only_there() {
    let session = HOLDER.parse().unwrap();
    let shown = Shown {
        holder: None,
        others: Vec::new(),
        present: vec![Occupant {
            session,
            lineage: Lineage(session),
            provider: Some(Provider::Claude),
            title: Some("Fix login".into()),
            state: Standing::Working,
        }],
        ..login()
    };
    let listed = text(&shown);
    assert!(
        listed.ends_with(
            "\
SESSION   PROVIDER  STATE    CONTEXT
1a2b3c4d  claude    working  in its worktree; \"Fix login\"

No edits, commits, pushes or pull request activity have been recorded yet.
What an agent does shows here within a minute."
        ),
        "{listed}"
    );
    assert!(!listed.contains(NOBODY), "{listed}");
    let json = show_json(&shown, None, NOW);
    assert_eq!(
        json["in_worktree"],
        json!([{"id": HOLDER, "provider": "claude", "title": "Fix login", "state": "working"}])
    );
    let mut cut_off = shown.clone();
    cut_off.present[0].state = Standing::CutOff;
    assert_eq!(
        show_json(&cut_off, None, NOW)["in_worktree"][0]["state"],
        "cut_off"
    );
    let asked_by_it = Shown {
        asker: Some(Lineage(session)),
        ..shown
    };
    assert!(text(&asked_by_it).contains("me; in its worktree"));
}

#[test]
fn a_worktree_chat_with_no_recorded_work_does_not_contradict_its_table() {
    let session = HOLDER.parse().unwrap();
    let idle_card = Shown {
        branch: Some("feat/config-reload".into()),
        worktree: Some("/work/app/.worktrees/config-reload".into()),
        column: Some(Column::Active),
        pull_request: None,
        holder: None,
        others: Vec::new(),
        present: vec![Occupant {
            session,
            lineage: Lineage(session),
            provider: Some(Provider::Claude),
            title: Some("cfg-reload · Add hot config reload settings".into()),
            state: Standing::Idle,
        }],
        ..Shown::default()
    };
    let listed = text(&idle_card);
    assert_eq!(
        listed,
        "\
feat/config-reload
active, no pull request found, in /work/app/.worktrees/config-reload

SESSION   PROVIDER  STATE  CONTEXT
1a2b3c4d  claude    idle   in its worktree; \"cfg-reload · Add hot config reload settings\"

No edits, commits, pushes or pull request activity have been recorded yet."
    );
    assert!(!listed.contains(NOBODY), "{listed}");
    assert!(!listed.contains("within a minute"), "{listed}");

    let incomplete_with_chat = Shown {
        pull_request: Some(PullRequest::numbered(7)),
        forge_error: Some("could not resolve host".into()),
        ..idle_card.clone()
    };
    let incomplete_text = text(&incomplete_with_chat);
    assert!(!incomplete_text.contains(UNSURE), "{incomplete_text}");
    assert!(!incomplete_text.contains(NOBODY), "{incomplete_text}");
    assert!(
        incomplete_text.contains(NO_RECORDED_WORK),
        "{incomplete_text}"
    );
    assert!(
        incomplete_text.ends_with(
            "GitHub could not be read, so someone may be missing: could not resolve host"
        ),
        "{incomplete_text}"
    );

    let empty_card = Shown {
        present: Vec::new(),
        ..idle_card
    };
    let empty_text = text(&empty_card);
    assert_eq!(
        empty_text,
        "\
feat/config-reload
active, no pull request found, in /work/app/.worktrees/config-reload

No chat or terminal on this computer is known to have worked on it."
    );
    assert!(!empty_text.contains(NO_RECORDED_WORK), "{empty_text}");
}

#[test]
fn a_url_or_a_path_is_looked_up_in_every_project() {
    for (subject, anywhere) in [
        ("https://github.com/acme/app/pull/7", true),
        ("acme/app#7", true),
        ("/work/app/.worktrees/login", true),
        ("#7", false),
        ("fix/login", false),
    ] {
        assert_eq!(
            names_its_project(&Subject::parse(subject)),
            anywhere,
            "{subject}"
        );
    }
}

#[test]
fn a_card_without_a_pull_request_is_named_by_its_branch_or_worktree() {
    let card = Shown {
        pull_request: None,
        column: Some(Column::InProgress),
        ..login()
    };
    assert!(
        text(&card).starts_with(
            "fix/login\nstarted, no pull request found, in /work/app/.worktrees/login\n\nSESSION"
        ),
        "{}",
        text(&card)
    );
    let detached = Shown {
        branch: None,
        ..card.clone()
    };
    assert!(
        text(&detached)
            .starts_with("/work/app/.worktrees/login\nstarted, no pull request found\n\nSESSION"),
        "{}",
        text(&detached)
    );
    // Whether it has one is not known while GitHub can't be read.
    let unread = Shown {
        worktree: None,
        column: None,
        forge_error: Some("not signed in".into()),
        ..card
    };
    assert!(
        text(&unread).starts_with("fix/login\n\nSESSION"),
        "{}",
        text(&unread)
    );
}

#[test]
fn json_states_the_pull_request_and_each_session_once() {
    assert_eq!(
        show_json(&login(), None, NOW),
        json!({
            "project": "app",
            "branch": "fix/login",
            "worktree": "/work/app/.worktrees/login",
            "column": "in_review",
            "pull_request": {
                "number": 7,
                "title": "Fix the login page",
                "url": "https://github.com/acme/app/pull/7",
                "state": "open",
                "checks": "passing",
                "review": "required",
            },
            "holder": holder_json(&holder(HOLDER), NOW, Detail::Sparse),
            "others": [{
                "id": REVIEWER,
                "provider": "codex",
                "title": "Review the login fix",
                "state": "working",
                "last_action": "reviewed",
                "last_at": (NOW - 2 * HOUR) / 1_000,
                "first_at": (NOW - 3 * HOUR) / 1_000,
            }],
        })
    );
}

/// Many sessions may have touched one pull request over its life.
#[test]
fn a_long_history_is_counted_past_the_first_rows() {
    let mut shown = login();
    let reviewer = shown.others[0].clone();
    shown.others = vec![reviewer; budget::DEFAULT_ROWS + 1];
    let text = text(&shown);
    assert!(text.contains("\n+2 more chats and terminals\n"), "{text}");
    assert!(
        text.contains("`cagents work show 7 --limit 0` lists them all"),
        "{text}"
    );
}

#[test]
fn waiting_and_failed_holders_suggest_requests_and_transcript() {
    for provider in [Provider::Claude, Provider::Omp] {
        let mut waiting = login();
        let holder = waiting.holder.as_mut().unwrap();
        holder.state = Standing::Waiting;
        holder.provider = Some(provider);
        let output = text(&waiting);
        assert!(
            output.ends_with("hint: `cagents agent requests 1a2b3c4d` lists what its holder asks"),
            "{provider:?}: {output}"
        );
        assert!(!output.contains("`cagents send "), "{provider:?}: {output}");
    }

    for state in [Standing::Failed, Standing::Crashed, Standing::CutOff] {
        let mut shown = login();
        shown.holder.as_mut().unwrap().state = state;
        let output = text(&shown);
        assert!(
            output.ends_with("hint: `cagents transcript 1a2b3c4d` reads its holder's chat"),
            "{state:?}: {output}"
        );
        assert!(!output.contains("`cagents send "), "{state:?}: {output}");

        let mut vibe = shown;
        vibe.holder.as_mut().unwrap().provider = Some(Provider::Vibe);
        let output = text(&vibe);
        assert!(!output.contains("hint:"), "{state:?} vibe: {output}");
    }

    let mut exited_vibe = login();
    let holder = exited_vibe.holder.as_mut().unwrap();
    holder.state = Standing::Exited;
    holder.provider = Some(Provider::Vibe);
    assert!(
        !text(&exited_vibe).contains("hint:"),
        "{}",
        text(&exited_vibe)
    );
}

#[test]
fn limit_controls_shown_sessions_and_how_to_show_them_all() {
    let mut shown = login();
    let reviewer = shown.others[0].clone();
    shown.others = vec![reviewer; budget::DEFAULT_ROWS + 1];

    let all = show_human(
        &shown,
        None,
        "cagents",
        "cagents work show 7 --limit 0",
        120,
        Some(0),
        NOW,
    );
    assert!(!all.contains("more chats and terminals"), "{all}");
    assert!(!all.contains("--limit 0"), "{all}");
    let table_rows = all
        .lines()
        .skip_while(|line| !line.starts_with("SESSION"))
        .skip(1)
        .take_while(|line| !line.starts_with("hint: "))
        .count();
    assert_eq!(table_rows, budget::DEFAULT_ROWS + 2, "{all}");

    let one = show_human(
        &shown,
        None,
        "cagents",
        "cagents work show 7 --limit 0",
        120,
        Some(1),
        NOW,
    );
    assert!(one.contains("\n+21 more chats and terminals\n"), "{one}");
    assert!(one.contains("1a2b3c4d"), "{one}");
    assert!(!one.contains("5e6f7a8b"), "{one}");

    assert_eq!(
        show_all_command("cagents", "7", None),
        "cagents work show 7 --limit 0"
    );
    assert_eq!(
        show_all_command("cagents", "#7", Some(std::path::Path::new("my repo"))),
        "cagents work show --project 'my repo' '#7' --limit 0"
    );
    assert_eq!(
        show_all_command("cagents", "-branch", Some(std::path::Path::new("-repo"))),
        "cagents work show --project=-repo --limit 0 -- -branch"
    );
}

#[test]
fn a_conflicting_pull_request_says_so_in_text_and_json() {
    let shown = login();
    let human = text_with(&shown, Some(false));
    assert!(
        human.starts_with(
            "#7 Fix the login page\n\
             open, conflicts, checks pass, review required; fix/login in /work/app/.worktrees/login\n"
        ),
        "{human}"
    );
    assert_eq!(
        show_json(&shown, Some(false), NOW)["pull_request"]["conflicts"],
        true
    );

    let mut draft = login();
    draft.pull_request.as_mut().unwrap().draft = true;
    let draft_human = text_with(&draft, Some(false));
    assert!(
        draft_human.starts_with(
            "#7 Fix the login page\n\
             draft, conflicts, checks pass, review required; fix/login in /work/app/.worktrees/login\n"
        ),
        "{draft_human}"
    );
    assert_eq!(
        show_json(&draft, Some(false), NOW)["pull_request"]["conflicts"],
        true
    );

    for mergeable in [Some(true), None] {
        let clean = text_with(&shown, mergeable);
        assert!(!clean.contains("conflicts"), "{clean}");
        assert_eq!(
            show_json(&shown, mergeable, NOW)["pull_request"].get("conflicts"),
            None
        );
    }

    for state in [PullRequestState::Closed, PullRequestState::Merged] {
        let mut finished = login();
        finished.pull_request.as_mut().unwrap().state = Some(state);
        let finished_human = text_with(&finished, Some(false));
        assert!(!finished_human.contains("conflicts"), "{finished_human}");
        assert_eq!(
            show_json(&finished, Some(false), NOW)["pull_request"].get("conflicts"),
            None
        );
    }
}

#[test]
fn board_mergeable_reads_conflict_status_from_matching_open_card() {
    let repo = Path::new("/work/app/.git");
    let make_item =
        |project: &str, number: u64, state: PullRequestState, mergeable: Option<bool>| {
            let mut card = super::super::tests::item();
            card.project = project.into();
            let pull = card.pull_request.as_mut().unwrap();
            pull.number = number;
            pull.state = state;
            pull.mergeable = mergeable;
            card
        };
    let make_board = |items| Board {
        generated_at_unix_ms: NOW,
        stale_after_days: 7,
        projects: Vec::new(),
        items,
        linear_unavailable: None,
    };

    // Ignores another project's pull request with the same number and closed
    // cards, and returns the conflict status from the matching open card.
    let board = make_board(vec![
        make_item("/work/other/.git", 7, PullRequestState::Open, Some(true)),
        make_item("/work/app/.git", 7, PullRequestState::Closed, Some(true)),
        make_item("/work/app/.git", 7, PullRequestState::Open, None),
        make_item("/work/app/.git", 7, PullRequestState::Open, Some(false)),
    ]);
    let from_board = |board: &Board, number| {
        let mut shown = login();
        shown.pull_request.as_mut().unwrap().number = number;
        mergeable(&shown, |project| {
            assert_eq!(project, repo);
            Some(board.clone())
        })
    };
    assert_eq!(from_board(&board, 7), Some(false));
    assert_eq!(from_board(&board, 8), None);

    let clean = make_board(vec![make_item(
        "/work/app/.git",
        7,
        PullRequestState::Open,
        Some(true),
    )]);
    assert_eq!(from_board(&clean, 7), Some(true));

    let closed_only = make_board(vec![make_item(
        "/work/app/.git",
        7,
        PullRequestState::Closed,
        Some(false),
    )]);
    assert_eq!(from_board(&closed_only, 7), None);
    assert_eq!(mergeable(&login(), |_| None), None);
}

/// Only an older daemon has to be asked for the whole board, and only of an
/// open pull request in a project.
#[test]
fn the_board_is_not_read_for_what_the_daemon_said() {
    let answer = |shown: &Shown| mergeable(shown, |_| panic!("the board was read"));
    let mut shown = login();
    for (merges, expected) in [
        (Merges::Cleanly, Some(true)),
        (Merges::WithConflicts, Some(false)),
        (Merges::Unknown, None),
    ] {
        shown.pull_request.as_mut().unwrap().merges = Some(merges);
        assert_eq!(answer(&shown), expected);
    }
    let mut elsewhere = shown.clone();
    elsewhere.project = None;
    elsewhere.pull_request.as_mut().unwrap().merges = Some(Merges::WithConflicts);
    assert_eq!(answer(&elsewhere), None);
    let mut merged = login();
    merged.pull_request.as_mut().unwrap().state = Some(PullRequestState::Merged);
    assert_eq!(answer(&merged), None);
}

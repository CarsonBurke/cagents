use super::super::tests::card;
use super::*;
use cagents::{
    work::Worktree,
    worktree_content::{Blocker, IgnoredEntry, Inspection, Verdict},
};

fn landed(branch: &str) -> Item {
    let mut item = card(branch, Column::Landed);
    item.sessions.clear();
    item.worktree = Some(Worktree {
        path: format!("/repo/.worktrees/{branch}").into(),
        primary: false,
        locked: false,
        created_at_unix_ms: None,
    });
    item
}

/// A plan by which removing the worktree at `path` loses nothing.
fn plan(path: &str) -> RemovalPlan {
    let branch = path.rsplit('/').next().unwrap();
    RemovalPlan {
        project: "/repo/.git".into(),
        project_name: "repo".into(),
        item: branch.into(),
        inspection: Inspection {
            path: path.into(),
            branch: Some(branch.into()),
            head: Some("0123456789abcdef0123456789abcdef01234567".into()),
            verdict: Verdict::Landed,
            landed_in: Some("refs/remotes/origin/main".into()),
            staged: 0,
            modified: 0,
            untracked: 0,
            untracked_bytes: 0,
            filtered: Vec::new(),
            nested: Vec::new(),
            ignored: vec![IgnoredEntry {
                path: "target/".into(),
                directory: true,
            }],
            ignored_total: 1,
            token: Some(format!("token of {branch}")),
        },
        merged_pull_request: Some(7),
        blocker: None,
    }
}

/// The plan of a blocked worktree is itself the reason; any other is followed
/// by what the person could do.
#[test]
fn a_refused_removal_gives_its_reason_once() {
    let mut plan = plan("/repo/.worktrees/blocked");
    let mut refused = |verdict| {
        plan.inspection.verdict = verdict;
        let described = plan_human(&plan, &[]);
        refused_plan(&plan, &described, Keep::Nothing, false)
    };
    let blocked = refused(Verdict::Blocked(Blocker::Locked)).unwrap();
    assert_eq!(
        blocked.matches("Removal is refused").count(),
        1,
        "{blocked}"
    );
    assert!(blocked.contains("the worktree is locked"), "{blocked}");
    let unsaved = refused(Verdict::Unsaved {
        uncommitted: true,
        unreachable: false,
        beyond_snapshot: false,
    })
    .unwrap();
    assert!(unsaved.ends_with("snapshot or discard it"), "{unsaved}");
    assert_eq!(refused(Verdict::Landed), None);
}

#[test]
fn only_landed_worktrees_nobody_uses_are_planned() {
    let mut main = landed("main");
    main.worktree.as_mut().unwrap().primary = true;
    let mut elsewhere = landed("elsewhere");
    elsewhere.column = Column::Stale;
    let mut gone = landed("gone");
    gone.worktree = None;
    let mut open = landed("open");
    open.sessions = card("open", Column::Landed).sessions;
    assert!(!open.sessions.is_empty());
    let items = vec![
        landed("done"),
        main,
        elsewhere,
        gone,
        open,
        landed("shell"),
        landed("holds"),
        landed("refused"),
        landed("slow"),
    ];
    let mut planned = Vec::new();
    let sorted = sort(
        items,
        Some(Path::new("/repo/.worktrees/shell/src")),
        |position, total, path| {
            assert_eq!((position, total), (planned.len(), 4));
            planned.push(path.clone());
            let stays = |reason: &str| Err(Unplanned::Stays(reason.to_owned()));
            match path.rsplit('/').next().unwrap() {
                "holds" => Ok(ClearingPlan {
                    plan: plan(&path),
                    stays: Some("it holds ignored files: .env".into()),
                }),
                "refused" => stays("The worktree is locked"),
                "slow" => stays("it couldn't be checked in time"),
                _ => Ok(ClearingPlan {
                    plan: plan(&path),
                    stays: None,
                }),
            }
        },
    )
    .ok()
    .unwrap();
    assert_eq!(
        planned,
        ["done", "holds", "refused", "slow"].map(|name| format!("/repo/.worktrees/{name}"))
    );
    assert_eq!(
        sorted
            .clear
            .iter()
            .map(|plan| &plan.item)
            .collect::<Vec<_>>(),
        ["done"]
    );
    assert_eq!(
        sorted
            .kept
            .iter()
            .map(|kept| (kept.item.as_str(), kept.reason.as_str()))
            .collect::<Vec<_>>(),
        [
            ("open", "a terminal or chat is open there"),
            ("shell", "this shell is inside it"),
            ("holds", "it holds ignored files: .env"),
            ("refused", "The worktree is locked"),
            ("slow", "it couldn't be checked in time"),
        ]
    );
}

/// Without a daemon to ask, nothing is known of the rest.
#[test]
fn a_lost_daemon_ends_the_check() {
    let mut asked = 0;
    let sorted = sort(vec![landed("a"), landed("b")], None, |_, _, _| {
        asked += 1;
        Err(Unplanned::Failed(AppError::new("connection", "gone")))
    });
    assert_eq!(sorted.err().unwrap().kind, "connection");
    assert_eq!(asked, 1);
}

#[test]
fn a_removal_saves_and_discards_nothing() {
    let scope = Scope::Project("/repo/.git".into());
    let mut plan = plan("/repo/.worktrees/a");
    let asked = removal(&plan, scope.clone(), true).unwrap();
    assert_eq!(
        asked,
        Removal {
            scope: scope.clone(),
            item: "/repo/.worktrees/a".into(),
            token: "token of a".into(),
            keep: Keep::Nothing,
            delete_branch: true,
        }
    );
    assert!(!removal(&plan, scope.clone(), false).unwrap().delete_branch);
    plan.inspection.branch = None;
    assert!(!removal(&plan, scope.clone(), true).unwrap().delete_branch);
    plan.inspection.token = None;
    assert_eq!(removal(&plan, scope, true), None);
}

/// Only what the daemon says of one worktree leaves the others to go.
#[test]
fn what_would_fail_alike_ends_the_run() {
    let remote = |code| ControlError::Remote {
        code,
        message: "The worktree changed".into(),
        retryable: false,
    };
    assert!(!ends(&remote(ProtocolErrorCode::InvalidRequest)));
    assert!(!ends(&remote(ProtocolErrorCode::Internal)));
    for alike in [
        ProtocolErrorCode::PermissionDenied,
        ProtocolErrorCode::DaemonShutdownCommitted,
        ProtocolErrorCode::StartupRecoveryHeld,
    ] {
        assert!(ends(&remote(alike)), "{alike:?}");
    }
    assert!(ends(&ControlError::ConnectionClosed));
    let broken = || std::io::Error::from(std::io::ErrorKind::BrokenPipe);
    let lost = ControlError::Frame(cagents::terminal_ipc::FrameError::Io(broken()));
    assert!(ends(&lost));
    assert_eq!(unanswered(lost, None).kind, "work_removal_unanswered");
    assert!(ends(&ControlError::Connect(broken())));
}

fn ran(project: Option<&str>) -> Ran<'_> {
    Ran {
        program: "cagents",
        project,
    }
}

fn removed(plan: &RemovalPlan) -> Removed {
    Removed {
        project: plan.project.clone(),
        path: plan.inspection.path.clone(),
        snapshot: None,
        deleted_branch: None,
        branch_error: None,
    }
}

fn run(refuse: &str, ends: bool) -> (Vec<String>, Cleared) {
    let plans = ["a", "b", "c"].map(|name| plan(&format!("/repo/.worktrees/{name}")));
    let mut tried = Vec::new();
    let cleared = clear(&plans, |_, plan| {
        tried.push(plan.item.clone());
        if plan.item == refuse {
            Err(Unremoved {
                error: AppError::new("rejected", "The worktree changed"),
                ends,
            })
        } else {
            Ok(removed(plan))
        }
    });
    (tried, cleared)
}

#[test]
fn one_refused_removal_leaves_the_others_to_go() {
    let (tried, cleared) = run("b", false);
    assert_eq!(tried, ["a", "b", "c"]);
    assert_eq!(cleared.removed.len(), 2);
    let human = cleared_human(&Sorted::default(), &cleared, ran(None), true);
    assert_eq!(
        human,
        "Removed 2 worktrees.\n\n\
         1 worktree couldn't be removed:\n  b: The worktree changed\n\
         Run `cagents work rm --landed --dry-run` to see what is left."
    );
}

#[test]
fn commits_that_were_moved_away_from_are_said_to_be_kept() {
    let (_, mut cleared) = run("none", false);
    cleared.removed[1].snapshot = Some(cagents::worktree_content::Snapshot {
        refname: "refs/cagents/snapshots/1-abc".into(),
        oid: "abc".into(),
    });
    assert_eq!(
        cleared_human(&Sorted::default(), &cleared, ran(None), true),
        "Removed 3 worktrees.\n\n\
         Commits that 1 worktree had moved away from are kept. \
         `cagents work snapshots` lists where."
    );
}

#[test]
fn follow_up_commands_carry_the_named_project() {
    let (_, mut cleared) = run("b", false);
    cleared.removed[0].snapshot = Some(cagents::worktree_content::Snapshot {
        refname: "refs/cagents/snapshots/1-abc".into(),
        oid: "abc".into(),
    });

    for (project, expected_flag) in [
        (None, ""),
        (Some("repo"), " --project repo"),
        (Some("my repo"), " --project 'my repo'"),
        (Some("-repo"), " --project=-repo"),
        (Some("-my repo"), " --project='-my repo'"),
    ] {
        let rendered = output(&Sorted::default(), &cleared, Some(ran(project)), true);
        assert_eq!(
            rendered.human,
            format!(
                "Removed 2 worktrees.\n\n\
                 Commits that 1 worktree had moved away from are kept. \
                 `cagents work snapshots{expected_flag}` lists where.\n\n\
                 1 worktree couldn't be removed:\n  b: The worktree changed\n\
                 Run `cagents work rm --landed{expected_flag} --dry-run` to see what is left."
            )
        );
    }

    let remote = cleared_human(
        &Sorted::default(),
        &cleared,
        Ran {
            program: "cagents --device fw16",
            project: Some("-my repo"),
        },
        true,
    );
    assert!(
        remote.contains("`cagents --device fw16 work snapshots --project='-my repo'` lists where."),
        "{remote}"
    );
    assert!(
        remote.ends_with(
            "Run `cagents --device fw16 work rm --landed --project='-my repo' --dry-run` to see what is left."
        ),
        "{remote}"
    );

    let program = super::super::super::format::program();
    for (project, expected_flag) in [
        (None, ""),
        (Some("my repo"), " --project 'my repo'"),
        (Some("-repo"), " --project=-repo"),
        (Some("-my repo"), " --project='-my repo'"),
    ] {
        let broken = std::io::Error::from(std::io::ErrorKind::BrokenPipe);
        let lost = ControlError::Frame(cagents::terminal_ipc::FrameError::Io(broken));
        let error = unanswered(lost, project);
        assert_eq!(error.kind, "work_removal_unanswered");
        assert!(
            error.message.ends_with(&format!(
                "Check `{program} work list{expected_flag}` and look for saved changes in \
                 `{program} work snapshots{expected_flag}`."
            )),
            "{}",
            error.message
        );
    }
}

/// The reasons are only pointed to where they weren't shown.
#[test]
fn what_stays_is_explained_once() {
    let sorted = Sorted {
        clear: Vec::new(),
        kept: vec![Kept {
            item: "b".into(),
            path: "/repo/.worktrees/b".into(),
            reason: "it holds ignored files: .env".into(),
        }],
    };
    let human = |explained| cleared_human(&sorted, &Cleared::default(), ran(None), explained);
    assert!(human(true).ends_with("1 more landed but stays."));
    assert!(human(false).ends_with("1 more landed but stays; --dry-run says why."));
}

#[test]
fn a_removal_that_ends_the_run_leaves_the_rest_untried() {
    let (tried, cleared) = run("b", true);
    assert_eq!(tried, ["a", "b"]);
    assert_eq!(cleared.removed.len(), 1);
    assert_eq!(
        cleared
            .failed
            .iter()
            .map(|failed| (failed.item.as_str(), failed.reason.as_str()))
            .collect::<Vec<_>>(),
        [("b", "The worktree changed")]
    );
    let output = output(&Sorted::default(), &cleared, Some(ran(None)), true);
    assert_eq!(output.data["untried"][0]["item"], "c");
    assert_eq!(
        output.human,
        "Removed 1 worktree.\n\n\
         1 worktree couldn't be removed:\n  b: The worktree changed\n\
         1 more wasn't tried.\n\
         Run `cagents work rm --landed --dry-run` to see what is left."
    );
}

#[test]
fn the_plan_lists_what_goes_and_why_the_rest_stays() {
    let sorted = Sorted {
        clear: vec![plan("/repo/.worktrees/a")],
        kept: vec![Kept {
            item: "b".into(),
            path: "/repo/.worktrees/b".into(),
            reason: "it holds ignored files: .env".into(),
        }],
    };
    assert_eq!(
        sorted_human(&sorted),
        "1 worktree landed and can be removed without losing anything:\n  \
         a  merged in #7\n\n\
         1 worktree landed but would stay:\n  \
         b: it holds ignored files: .env"
    );
    let output = output(&sorted, &Cleared::default(), None, false);
    assert_eq!(output.data["removed"], Value::Null);
    assert_eq!(output.data["plans"][0]["item"], "a");
    assert_eq!(output.data["kept"][0]["item"], "b");
}

/// Nothing that saves, discards or names one worktree applies to all of them.
#[test]
fn landed_takes_no_card_and_no_way_to_lose_work() {
    use clap::Parser;
    let parse = |arguments: &[&str]| {
        super::super::super::Cli::try_parse_from([&["cagents", "work", "rm"], arguments].concat())
            .is_ok()
    };
    assert!(parse(&["--landed", "--dry-run"]));
    assert!(parse(&["--landed", "--fetch", "--dry-run"]));
    assert!(parse(&["--landed", "--fetch", "--yes"]));
    assert!(parse(&["--landed", "--project", "repo", "--dry-run"]));
    assert!(parse(&["--landed", "--project=-repo", "--dry-run"]));
    assert!(parse(&["--landed", "--project=-my repo", "--dry-run"]));
    assert!(!parse(&["--landed", "--project", "-repo", "--dry-run"]));
    assert!(parse(&["--landed", "--yes", "--delete-branch"]));
    assert!(parse(&["fix/login", "--yes"]));
    assert!(!parse(&[]));
    for refused in ["fix/login", "--discard", "--snapshot", "--token=a"] {
        assert!(!parse(&["--landed", refused]), "{refused}");
    }
}

#[test]
fn prepare_board_fetches_before_reading_a_fresh_board_and_stops_on_fetch_error() {
    let empty_board = || Board {
        generated_at_unix_ms: 0,
        stale_after_days: 7,
        projects: Vec::new(),
        items: Vec::new(),
        linear_unavailable: None,
    };

    let mut steps = Vec::new();
    prepare_board(
        &mut steps,
        true,
        |steps| {
            steps.push("fetch");
            Ok(())
        },
        |steps, fresh| {
            assert!(fresh);
            steps.push("board:fresh");
            Ok(empty_board())
        },
    )
    .unwrap();
    assert_eq!(steps, ["fetch", "board:fresh"]);

    let mut skipped = Vec::new();
    prepare_board(
        &mut skipped,
        false,
        |steps| {
            steps.push("fetch");
            Ok(())
        },
        |steps, fresh| {
            assert!(!fresh);
            steps.push("board:cached");
            Ok(empty_board())
        },
    )
    .unwrap();
    assert_eq!(skipped, ["board:cached"]);

    let mut failed = Vec::new();
    let error = prepare_board(
        &mut failed,
        true,
        |steps| {
            steps.push("fetch");
            Err(AppError::new(
                "rejected",
                "Fetching failed: remote unreachable",
            ))
        },
        |steps, _| {
            steps.push("board");
            Ok(empty_board())
        },
    )
    .unwrap_err();
    assert_eq!(failed, ["fetch"]);
    assert_eq!(error.message, "Fetching failed: remote unreachable");
}

#[test]
fn dirty_or_active_merged_worktrees_are_reported_in_kept_instead_of_omitted() {
    let merged = |branch: &str, column: Column| {
        let mut item = landed(branch);
        item.column = column;
        item.derived = column;
        item.dirty = Some(cagents::work::Dirty::default());
        let pull_request = item.pull_request.as_mut().unwrap();
        pull_request.state = PullRequestState::Merged;
        pull_request.contains_local_head = true;
        item
    };

    let mut dirty = merged("dirty", Column::InProgress);
    dirty.dirty.as_mut().unwrap().paths = 2;

    let mut active_session = merged("active-session", Column::Active);
    active_session.sessions = card("active-session", Column::Active).sessions;

    let mut ahead = merged("ahead", Column::InProgress);
    ahead.pull_request.as_mut().unwrap().contains_local_head = false;

    let mut ahead_and_dirty = merged("ahead-dirty", Column::Active);
    ahead_and_dirty
        .pull_request
        .as_mut()
        .unwrap()
        .contains_local_head = false;
    ahead_and_dirty.dirty.as_mut().unwrap().paths = 1;

    let mut unread = merged("unread", Column::InProgress);
    unread.dirty = None;
    unread.error = Some("git status failed".into());

    let mut pinned_away = merged("pinned-away", Column::InProgress);
    pinned_away.pinned = true;

    let mut open_dirty = landed("open-dirty");
    open_dirty.column = Column::InReview;
    open_dirty.pull_request.as_mut().unwrap().state = PullRequestState::Open;

    let mut planned = Vec::new();
    let sorted = sort(
        vec![
            landed("clean"),
            dirty,
            active_session,
            ahead,
            ahead_and_dirty,
            unread,
            pinned_away,
            open_dirty,
        ],
        None,
        |_, _, path| {
            planned.push(path.clone());
            Ok(ClearingPlan {
                plan: plan(&path),
                stays: None,
            })
        },
    )
    .unwrap();

    assert_eq!(planned, ["/repo/.worktrees/clean"]);
    assert_eq!(
        sorted
            .kept
            .iter()
            .map(|kept| (kept.item.as_str(), kept.reason.as_str()))
            .collect::<Vec<_>>(),
        [
            ("dirty", "it has uncommitted changes"),
            ("active-session", "a terminal or chat is open there"),
            ("ahead", "it has commits beyond its merged pull request"),
            (
                "ahead-dirty",
                "it has commits beyond its merged pull request; it has uncommitted changes",
            ),
            ("unread", "its changes could not be read: git status failed"),
        ]
    );
}

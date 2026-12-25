use super::super::tests::{card, hosted_agent_context};
use super::*;
use cagents::{
    work::Worktree,
    worktree_content::{IgnoredEntry, Inspection, Verdict},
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
    }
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
    assert_eq!(unanswered(lost).kind, "work_removal_unanswered");
    assert!(ends(&ControlError::Connect(broken())));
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
    let human = cleared_human(&Sorted::default(), &cleared, "cagents", true);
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
        cleared_human(&Sorted::default(), &cleared, "cagents", true),
        "Removed 3 worktrees.\n\n\
         Commits that 1 worktree had moved away from are kept. \
         `cagents work snapshots` lists where."
    );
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
        ..Sorted::default()
    };
    let human = |explained| cleared_human(&sorted, &Cleared::default(), "cagents", explained);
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
    let output = output(&Sorted::default(), &cleared, Some("cagents"), true);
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
        ..Sorted::default()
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

/// With the setting on, a dry run adds why the daemon leaves a worktree, but
/// doesn't repeat what the command says itself.
#[test]
fn a_dry_run_says_what_else_keeps_the_daemon_from_deleting() {
    use cagents::work::StayingWorktree;

    let kept = |item: &str, reason: &str| Kept {
        item: item.into(),
        path: format!("/repo/.worktrees/{item}").into(),
        reason: reason.into(),
    };
    let ignored = "it holds ignored files: .env";
    let mut sorted = Sorted {
        clear: ["pinned", "unread", "new"]
            .map(|name| plan(&format!("/repo/.worktrees/{name}")))
            .into(),
        kept: vec![
            kept("same", ignored),
            kept("other", ignored),
            kept("used", "vim is using it; close it and retry"),
        ],
        ..Sorted::default()
    };
    let staying = |project: &str, item: &str, reason: Option<&str>| StayingWorktree {
        project: project.into(),
        item: item.into(),
        reason: reason.map(str::to_owned),
    };
    let pinned = "you pinned its card on the Work board";
    let left = Staying::Left(vec![
        staying("/repo/.git", "pinned", Some(pinned)),
        staying("/repo/.git", "unread", None),
        staying("/else/.git", "new", Some("it is locked")),
        staying("/repo/.git", "same", Some(ignored)),
        staying("/repo/.git", "used", Some("vim is using it")),
        staying("/repo/.git", "other", Some("it is locked")),
    ]);
    let project = Path::new("/repo/.git");
    for nothing in [Staying::Off, Staying::NotLooked] {
        assert_eq!(left_by_setting(&sorted, project, nothing), None);
    }
    sorted.left_by_setting = left_by_setting(&sorted, project, left);
    let expected = vec![kept("pinned", pinned), kept("other", "it is locked")];
    assert_eq!(sorted.left_by_setting, Some(expected));
    assert!(sorted_human(&sorted).ends_with(
        "\n\n2 worktrees left alone although \"Delete finished worktrees\" is on:\n  \
         pinned: you pinned its card on the Work board\n  \
         other: it is locked"
    ));

    let sorted = Sorted {
        left_by_setting_error: Some("no answer\nin time".into()),
        ..Sorted::default()
    };
    assert_eq!(
        sorted_human(&sorted),
        "No landed worktree can be removed without losing anything.\n\n\
         Couldn't read what \"Delete finished worktrees\" leaves alone, and why: \
         no answer in time"
    );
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
    assert!(parse(&["--landed", "--yes", "--delete-branch"]));
    assert!(parse(&["fix/login", "--yes"]));
    assert!(!parse(&[]));
    for refused in [
        "fix/login",
        "--discard",
        "--snapshot",
        "--token=a",
        "--fetch",
    ] {
        assert!(!parse(&["--landed", refused]), "{refused}");
    }
}

/// An agent is told before the project is even looked up, not after its
/// worktrees were checked for minutes.
#[test]
fn an_agent_is_refused_before_any_check() {
    use clap::Parser;
    let cli = super::super::super::Cli::try_parse_from([
        "cagents",
        "work",
        "rm",
        "--landed",
        "--yes",
        "--project",
        "/nonexistent/project",
    ])
    .unwrap();
    let super::super::super::TopCommand::Work {
        command: Some(command),
        ..
    } = cli.command
    else {
        panic!("a work command");
    };
    let refused = super::super::execute_with_context(command, &hosted_agent_context())
        .err()
        .unwrap();
    assert_eq!(refused.kind, "work_removal_user_only");
}

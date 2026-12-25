use super::*;
use crate::{
    candidates::steward::Mode,
    work::{Column, Project, PullRequest, Worktree},
};

const REPOSITORY: &str = "/repo/.git";
const ADDRESS: &str = "https://github.com/o/r/pull/7";

fn card(branch: &str, state: Option<PullRequestState>) -> Item {
    Item {
        project: REPOSITORY.into(),
        project_name: "repo".into(),
        key: ItemKey::Branch(branch.into()),
        branch: Some(branch.into()),
        worktree: Some(Worktree {
            path: format!("/repo/.worktrees/{branch}").into(),
            primary: false,
            locked: false,
            created_at_unix_ms: None,
        }),
        head: None,
        comparison: None,
        dirty: Some(Default::default()),
        pull_request: state.map(|state| PullRequest {
            number: 7,
            title: "Feature".into(),
            url: ADDRESS.into(),
            state,
            draft: false,
            head_oid: "abc".into(),
            contains_local_head: true,
            checks: None,
            review: None,
            updated_at: "2026-10-21T00:00:00Z".into(),
            read: None,
            size: None,
            created_at: None,
            mergeable: None,
        }),
        linear: None,
        sessions: Vec::new(),
        last_activity: None,
        error: None,
        column: Column::InProgress,
        derived: Column::InProgress,
        pinned: false,
        head_comparison: None,
        subject: None,
        summary: None,
        size: None,
    }
}

fn board(items: Vec<Item>) -> Board {
    Board {
        generated_at_unix_ms: 1,
        stale_after_days: 14,
        projects: vec![Project {
            repository: REPOSITORY.into(),
            name: "repo".into(),
            root: Some("/repo".into()),
            base: Some("origin/main".into()),
            scanned_at_unix_ms: Some(1),
            scan_error: None,
            forge: Forge::Synced {
                at_unix_ms: 1,
                error: None,
            },
        }],
        items,
        linear_unavailable: None,
    }
}

fn waiting(branch: &str, pull_request: Option<&str>) -> Waiting {
    Waiting {
        attempt: Uuid::from_u128(1),
        item: ItemRef {
            project: REPOSITORY.into(),
            key: ItemKey::Branch(branch.into()),
            pull_request: pull_request.map(Into::into),
        },
        mode: Mode::Merge,
    }
}

fn work(look: Look) -> Work {
    match look {
        Look::Work(work) => work,
        look => panic!("nothing to work on: {look:?}"),
    }
}

#[test]
fn an_item_is_worked_on_in_its_worktree_as_it_stands_now() {
    // Its pull request was opened after it was marked.
    let opened = board(vec![card("fix", Some(PullRequestState::Open))]);
    let found = work(look(Some(&opened), &waiting("fix", None)));
    assert_eq!(found.worktree, Some("/repo/.worktrees/fix".into()));
    assert_eq!(found.branch.as_deref(), Some("fix"));
    assert_eq!(found.pull_request.as_deref(), Some(ADDRESS));
    assert_eq!(found.mode, Mode::Merge);

    let mut remote = card("fix", Some(PullRequestState::Open));
    remote.worktree = None;
    let found = look(Some(&board(vec![remote])), &waiting("fix", Some(ADDRESS)));
    assert_eq!(work(found).worktree, None);

    // What was committed after a merge is other work.
    let mut went_on = card("fix", Some(PullRequestState::Merged));
    went_on.dirty = Some(crate::work::Dirty {
        paths: 1,
        ..Default::default()
    });
    let found = look(Some(&board(vec![went_on])), &waiting("fix", None));
    assert_eq!(work(found).pull_request, None);
}

#[test]
fn an_item_finished_or_gone_before_its_turn_ends_without_a_run() {
    let ended = |board: &Board, waiting: &Waiting| match look(Some(board), waiting) {
        Look::Ended(state, _) => state,
        look => panic!("it isn't over: {look:?}"),
    };
    let merged = board(vec![card("fix", Some(PullRequestState::Merged))]);
    assert_eq!(ended(&merged, &waiting("fix", None)), State::Done);
    assert_eq!(ended(&merged, &waiting("fix", Some(ADDRESS))), State::Done);
    let empty = board(Vec::new());
    assert_eq!(ended(&empty, &waiting("fix", None)), State::Failed);
    assert_eq!(
        ended(&empty, &waiting("fix", Some(ADDRESS))),
        State::NeedsMe
    );
}

#[test]
fn an_item_waits_while_an_agent_is_in_the_middle_of_work_in_its_worktree() {
    use crate::agent::ActivityState;
    let its = waiting("fix", None).item;
    let with = |provider, state| {
        let mut card = card("fix", None);
        card.sessions.push(crate::work::Session {
            id: crate::model::TerminalId::new(),
            provider,
            title: None,
            state,
            background: None,
            standing: None,
        });
        occupied(&board(vec![card]), &its)
    };
    let agent = Some(crate::agent::Provider::Claude);
    assert_eq!(with(agent, ActivityState::Working), Some(CHAT_WORKS));
    assert_eq!(with(agent, ActivityState::Question), Some(CHAT_ASKS));
    assert_eq!(with(agent, ActivityState::Idle), None);
    assert_eq!(with(None, ActivityState::Working), None, "a plain terminal");
}

#[test]
fn an_item_waits_while_the_board_cannot_speak_for_it() {
    let its = waiting("fix", Some(ADDRESS));
    assert_eq!(look(None, &its), Look::Wait(Some(PROJECT_CLOSED)));
    let mut unread = board(Vec::new());
    unread.projects[0].scanned_at_unix_ms = None;
    assert_eq!(look(Some(&unread), &waiting("fix", None)), Look::Wait(None));
    for forge in [
        Forge::Pending,
        Forge::Unavailable {
            reason: "Signed out".into(),
        },
        Forge::Synced {
            at_unix_ms: 1,
            error: Some("Offline".into()),
        },
    ] {
        let mut offline = board(Vec::new());
        offline.projects[0].forge = forge;
        let look = look(Some(&offline), &its);
        assert!(matches!(look, Look::Wait(_)), "{look:?}");
    }
}

#[test]
fn a_pull_request_that_may_have_merged_since_it_was_read_waits_but_a_branch_does_not() {
    let read = |state| {
        let mut offline = board(vec![card("fix", state)]);
        offline.projects[0].forge = Forge::Synced {
            at_unix_ms: 1,
            error: Some("Offline".into()),
        };
        look(Some(&offline), &waiting("fix", None))
    };
    let open = read(Some(PullRequestState::Open));
    assert_eq!(open, Look::Wait(Some(GITHUB_UNREAD)));
    assert!(matches!(read(None), Look::Work(_)));
}

#[test]
fn only_an_open_pull_request_is_taken_for_the_one_a_run_opened() {
    let marked = waiting("fix", None).item;
    let known = |state| opened(&board(vec![card("fix", state)]), &marked);
    let noted = waiting("fix", Some("https://github.com/o/r/pull/6")).item;
    let open = board(vec![card("fix", Some(PullRequestState::Open))]);
    assert_eq!(opened(&open, &noted).as_deref(), Some(ADDRESS));
    assert_eq!(
        known(Some(PullRequestState::Open)).as_deref(),
        Some(ADDRESS)
    );
    assert_eq!(known(Some(PullRequestState::Merged)), None);
    assert_eq!(known(None), None);
}

#[test]
fn a_part_of_a_checkout_is_that_checkout_and_a_worktree_in_it_is_not() {
    let directory = tempfile::tempdir().unwrap();
    let app = directory.path().join("app");
    let worktree = app.join(".worktrees/fix");
    std::fs::create_dir_all(app.join(".git")).unwrap();
    std::fs::create_dir_all(app.join("web/src")).unwrap();
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::write(worktree.join(".git"), "gitdir: elsewhere").unwrap();
    assert_eq!(checkout_of(&app.join("web/src")), app);
    assert_eq!(checkout_of(&app), app);
    assert_eq!(checkout_of(&worktree), worktree);
}

#[test]
fn a_folder_is_in_a_checkout_however_its_path_is_spelled() {
    let directory = tempfile::tempdir().unwrap();
    let app = directory.path().join("app");
    let worktree = app.join(".worktrees/fix");
    let part = worktree.join("web");
    std::fs::create_dir_all(app.join(".git")).unwrap();
    std::fs::create_dir_all(&part).unwrap();
    std::fs::write(worktree.join(".git"), "gitdir: elsewhere").unwrap();
    let link = directory.path().join("link");
    std::os::unix::fs::symlink(&app, &link).unwrap();
    assert!(any_in_checkout(&[part], &link.join(".worktrees/fix")));
    assert!(!any_in_checkout(
        &[app, directory.path().join("gone")],
        &worktree
    ));
}

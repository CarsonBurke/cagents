use super::*;
use crate::{
    work::{Activity, Column, Head, ItemKey, PullRequest},
    worktree_content::{IgnoredEntry, Inspection},
};

/// A plan by which removing the worktree loses nothing.
fn plan(change: impl FnOnce(&mut Inspection)) -> RemovalPlan {
    let mut inspection = Inspection {
        path: "/repo/.worktrees/a".into(),
        branch: Some("a".into()),
        head: Some("1".repeat(40)),
        verdict: Verdict::Landed,
        landed_in: Some("refs/remotes/origin/main".into()),
        staged: 0,
        modified: 0,
        untracked: 0,
        untracked_bytes: 0,
        filtered: Vec::new(),
        nested: Vec::new(),
        ignored: vec![entry("target/", true)],
        ignored_total: 1,
        token: Some("token".into()),
    };
    change(&mut inspection);
    RemovalPlan {
        project: "/repo/.git".into(),
        project_name: "repo".into(),
        item: "a".into(),
        inspection,
        merged_pull_request: Some(7),
    }
}

fn entry(path: &str, directory: bool) -> IgnoredEntry {
    IgnoredEntry {
        path: path.into(),
        directory,
    }
}

#[test]
fn only_a_worktree_that_loses_nothing_goes() {
    const MAIN: Option<&str> = Some("refs/remotes/origin/main");
    let loses = |change: fn(&mut Inspection)| loses(&plan(change), MAIN);
    assert_eq!(loses(|_| {}), None);
    assert!(
        loses(|found| found.verdict = Verdict::Unsaved {
            uncommitted: true,
            unreachable: false,
            beyond_snapshot: false,
        })
        .is_some()
    );
    // Its commits are safe on its branch, but they landed nowhere.
    assert!(loses(|found| found.verdict = Verdict::CommitsKept).is_some());
    assert!(loses(|found| found.nested = vec!["clone".into()]).is_some());
    assert!(loses(|found| found.filtered = vec!["a.ipynb".into()]).is_some());
    assert!(loses(|found| found.token = None).is_some());
    // The branch a pull request merged into may go without reaching main.
    assert_eq!(
        loses(|found| found.landed_in = Some("refs/remotes/origin/part-1".into())).unwrap(),
        "it landed in origin/part-1, not in the default branch"
    );
}

#[test]
fn ignored_files_are_named_up_to_a_few() {
    let holds = |paths: &[&str]| {
        let notable = paths
            .iter()
            .map(|path| RepoPath::parse(*path).unwrap())
            .collect::<Vec<_>>();
        holds_ignored(&notable)
    };
    assert_eq!(holds(&[]), None);
    assert_eq!(
        holds(&[".env", "target/.env"]).unwrap(),
        "it holds ignored files: .env, target/.env"
    );
    assert_eq!(
        holds(&["a", "b", "c", "d", "e"]).unwrap(),
        "it holds ignored files: a, b, c, 2 more"
    );
}

#[test]
fn a_worktree_worked_in_lately_stays() {
    let now = 10 * ACTIVE_WINDOW_MS;
    let item = Item {
        project: "/repo/.git".into(),
        project_name: "repo".into(),
        key: ItemKey::Branch("a".into()),
        branch: Some("a".into()),
        worktree: None,
        head: None,
        comparison: None,
        dirty: None,
        pull_request: None,
        linear: None,
        sessions: Vec::new(),
        last_activity: None,
        error: None,
        column: Column::Landed,
        derived: Column::Landed,
        pinned: false,
        head_comparison: None,
        subject: None,
        summary: None,
        size: None,
    };
    assert!(in_recent_use(&item, now).is_none());
    let recent = |age, source| {
        let mut item = item.clone();
        item.last_activity = Some(Activity {
            at_unix_ms: now - age,
            source,
        });
        in_recent_use(&item, now).is_some()
    };
    for source in [
        ActivitySource::Commit,
        ActivitySource::Files,
        ActivitySource::Session,
    ] {
        assert!(recent(ACTIVE_WINDOW_MS, source));
        assert!(!recent(ACTIVE_WINDOW_MS + 1, source));
    }
    // Nothing was done in it.
    assert!(!recent(0, ActivitySource::Created));
    assert!(!recent(0, ActivitySource::PullRequest));

    // The card of a merged pull request shows the merge as its activity, so
    // its last commit is asked for by itself.
    let committed = |age, state| {
        let mut item = item.clone();
        item.last_activity = Some(Activity {
            at_unix_ms: now,
            source: ActivitySource::PullRequest,
        });
        item.head = Some(Head {
            oid: "1".repeat(40),
            committed_at_unix_ms: Some(now - age),
        });
        item.pull_request = Some(PullRequest {
            number: 7,
            title: "Feature".into(),
            url: "https://github.com/o/r/pull/7".into(),
            state,
            draft: false,
            head_oid: "1".repeat(40),
            contains_local_head: true,
            checks: None,
            review: None,
            updated_at: "2026-10-21T00:00:00Z".into(),
            read: None,
            size: None,
            created_at: None,
            mergeable: None,
        });
        in_recent_use(&item, now).is_some()
    };
    assert!(committed(ACTIVE_WINDOW_MS, PullRequestState::Merged));
    assert!(!committed(ACTIVE_WINDOW_MS + 1, PullRequestState::Merged));
    assert!(!committed(0, PullRequestState::Open));
}

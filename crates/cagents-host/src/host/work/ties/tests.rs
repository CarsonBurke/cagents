use super::*;
use crate::{github::GitHubRepoKey, model::WorktreeId, work::Read};

const NOON: u64 = 1_790_856_000_000;

fn worktree(path: &str, branch: Option<&str>) -> scan::Worktree {
    scan::Worktree {
        id: WorktreeId::new(),
        path: path.into(),
        primary: false,
        locked: false,
        created_at_unix_ms: None,
        branch: branch.map(str::to_owned),
        head: None,
        comparison: None,
        dirty: None,
        link: None,
        error: None,
        status_read_at: None,
    }
}

fn pull_request(number: u64, branch: &str, state: &str, closed_at: Option<&str>) -> PullRequest {
    serde_json::from_value(serde_json::json!({
        "number": number,
        "title": "Title",
        "state": state,
        "isDraft": false,
        "headRefName": branch,
        "headRefOid": "oid",
        "headRepository": {"name": "repo"},
        "headRepositoryOwner": {"login": if branch == "forked" { "you" } else { "me" }},
        "baseRefName": "main",
        "updatedAt": "2026-10-01T12:00:00Z",
        "closedAt": closed_at,
        "url": format!("https://github.com/me/repo/pull/{number}"),
    }))
    .unwrap()
}

#[test]
fn a_worktree_is_named_by_its_branch_unless_two_have_it() {
    let local = scan::Local {
        worktrees: vec![
            worktree("/one", Some("fix")),
            worktree("/two", None),
            worktree("/three", Some("twice")),
            worktree("/four", Some("twice")),
        ],
        ..scan::Local::default()
    };
    let names = names(Some(&local), &Forge::Pending, None);
    assert_eq!(
        names.branches,
        BTreeMap::from([("worktree:/one".into(), "branch:fix".into())])
    );
    assert!(names.pull_requests.is_empty());
}

#[test]
fn a_branch_has_its_pull_requests_in_order_and_until_when() {
    let repository = GitHubRepoKey::new("github.com", None, "me", "repo").unwrap();
    let read = |at_unix_ms| Read {
        at_unix_ms,
        reader: 1,
    };
    let snapshot = forge::Snapshot {
        repository: repository.clone(),
        remotes: vec![repository],
        pull_requests: vec![
            pull_request(9, "fix", "OPEN", None),
            pull_request(8, "forked", "OPEN", None),
            pull_request(7, "fix", "MERGED", Some("2026-10-01T12:00:00Z")),
            pull_request(6, "fix", "CLOSED", None),
        ],
        others: BTreeMap::from([("theirs".into(), pull_request(5, "theirs", "OPEN", None))]),
        read: Some(read(NOON)),
        others_read: BTreeMap::from([("theirs".into(), read(NOON + 1))]),
        validator: None,
    };
    let synced = Forge::Synced {
        at_unix_ms: NOON + 5,
        error: None,
    };
    let known = |forge: &Forge, branch: &str| {
        let names = names(None, forge, Some(&snapshot));
        names.pull_requests[&format!("branch:{branch}")]
            .iter()
            .map(|opened| (opened.canonical.clone(), opened.until_unix_ms))
            .collect::<Vec<_>>()
    };
    let of = |number: u32, until| (format!("github.com/me/repo#{number}"), until);
    // One that closed nobody knows when is left out.
    assert_eq!(known(&synced, "fix"), [of(7, NOON), of(9, NOON + 5)]);
    assert_eq!(known(&Forge::Pending, "fix"), [of(7, NOON), of(9, NOON)]);
    assert_eq!(known(&synced, "theirs"), [of(5, NOON + 1)]);
    assert_eq!(known(&synced, "forked"), [], "from no remote of this one");
}

/// What a scan and a poll find reaches the comments without anyone asking.
#[test]
fn what_the_board_learns_settles_the_comments() {
    use crate::{
        agent_execution::Authority,
        candidates::items::{ItemRef, ItemRequest},
    };

    let (_temp, host, repo, _) = crate::host::candidates::tests::fixture();
    let candidates = host.services().candidates().unwrap();
    let work = Handle::idle(std::sync::Arc::downgrade(&host));
    let project = repo.join(".git");
    let item = ItemRef {
        project: project.clone(),
        key: ItemKey::Worktree("/one".into()),
        pull_request: None,
        worktree: None,
    };
    let ask = |request| {
        candidates
            .process_items(&host, Authority::default(), request)
            .unwrap()
    };
    ask(ItemRequest::Comment {
        item,
        id: uuid::Uuid::new_v4(),
        text: "Why?".into(),
        place: None,
    });
    let filed = || {
        ask(ItemRequest::Waiting { after: None })
            .remove(0)
            .item
            .unwrap()
    };
    let id = {
        let mut shared = work.shared();
        let tracked = shared.track(&project, "repo", 0, None);
        tracked.id
    };
    work.tie_items(&project);
    assert_eq!(filed().key, ItemKey::Worktree("/one".into()));
    let job = super::super::Job {
        repository: project.clone(),
        id,
        previous: None,
        change: Default::default(),
        full: false,
        in_use: Default::default(),
        hints: Default::default(),
        sequence: 1,
    };
    work.publish(
        job,
        Ok(scan::Local {
            worktrees: vec![worktree("/one", Some("fix"))],
            ..scan::Local::default()
        }),
    );
    assert_eq!(filed().key, ItemKey::Branch("fix".into()));

    let repository = GitHubRepoKey::new("github.com", None, "me", "repo").unwrap();
    let mut polled = false;
    work.forge_tick(&mut Default::default(), |_, _, _, _| {
        assert!(!std::mem::replace(&mut polled, true));
        forge::Outcome::Synced(forge::Snapshot {
            repository: repository.clone(),
            remotes: vec![repository.clone()],
            pull_requests: vec![pull_request(9, "fix", "OPEN", None)],
            others: BTreeMap::new(),
            read: Some(Read {
                at_unix_ms: u64::MAX,
                reader: 1,
            }),
            others_read: BTreeMap::new(),
            validator: None,
        })
    });
    assert!(polled);
    assert_eq!(
        filed().pull_request.as_deref(),
        Some("https://github.com/me/repo/pull/9")
    );
}

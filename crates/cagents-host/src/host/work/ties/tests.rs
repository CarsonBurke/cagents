use super::*;
use crate::{github::GitHubRepoKey, work::Read};
use std::collections::BTreeMap;

const NOON: u64 = 1_790_856_000_000;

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
fn a_branch_has_its_pull_requests_in_order_and_until_when() {
    let repository = GitHubRepoKey::new("github.com", None, "me", "repo").unwrap();
    let read = |at_unix_ms| Read {
        at_unix_ms,
        reader: 1,
        checks_at_unix_ms: at_unix_ms,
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
        opened_from(forge, &snapshot)[&format!("branch:{branch}")]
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

/// What a poll finds reaches the comments without anyone asking.
#[test]
fn what_a_poll_learns_settles_the_comments() {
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
        key: ItemKey::Branch("fix".into()),
        pull_request: None,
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
        head: None,
    });
    let filed = || {
        ask(ItemRequest::Waiting { after: None })
            .remove(0)
            .item
            .unwrap()
    };
    // A poll needs a checkout that a scan found.
    work.shared().track(&project, "repo", 0, None).local = Some(Default::default());
    assert_eq!(filed().pull_request, None);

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
                checks_at_unix_ms: u64::MAX,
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

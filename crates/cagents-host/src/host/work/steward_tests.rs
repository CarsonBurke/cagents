//! Marking work for the steward queue, on a real repository's board.

use super::{
    holders::tests::{Daemon, list, unmerged},
    *,
};
use crate::{
    agent_execution::{Authority, mailbox::Seal},
    candidates::{
        items::ItemRef,
        steward::{Mode, Queue, Request, State},
    },
    host::{agent_execution::mailbox::Courier, automations::merges, candidates::steward::process},
    terminal_ipc::ProtocolError,
    work::ItemKey,
};

const ADDRESS: &str = "https://github.com/owner/repo/pull/7";

fn mark(daemon: &Daemon, item: ItemRef, mode: Mode) -> Result<Queue, ProtocolError> {
    let request = Request::Mark {
        items: vec![item],
        mode,
    };
    process(&daemon.host, &Authority::default(), request)
}

fn branch(daemon: &Daemon, name: &str) -> ItemRef {
    ItemRef {
        project: daemon.repository(),
        key: ItemKey::Branch(name.into()),
        pull_request: None,
    }
}

#[test]
fn work_is_marked_once_from_its_branch_or_its_pull_requests_page() {
    let daemon = Daemon::new();
    let board = daemon.work.glance(&daemon.host, &Scope::All).unwrap();
    let card = board
        .items
        .iter()
        .find(|item| item.branch.as_deref() == Some("fix/login"))
        .unwrap();
    let address = card.pull_request.as_ref().unwrap().url.clone();
    let page = ItemRef::of_pull_request(address.clone(), "fix/login");
    let queue = mark(&daemon, page, Mode::Soft).unwrap();
    let [entry] = queue.entries.as_slice() else {
        panic!("one is marked: {queue:?}");
    };
    assert_eq!(entry.item, ItemRef::of(card), "named as the board names it");
    assert_eq!(entry.state, State::Queued);
    assert_eq!(entry.automation, None, "no automation takes it");

    let queue = mark(&daemon, branch(&daemon, "fix/login"), Mode::Merge).unwrap();
    assert_eq!(queue.entries.len(), 1);
    assert_eq!(queue.entries[0].mode, Mode::Merge);
    assert_eq!(queue.entries[0].item.pull_request, Some(address));
}

#[test]
fn only_work_that_an_open_project_shows_is_marked() {
    let daemon = Daemon::new();
    let refused = |item| mark(&daemon, item, Mode::Soft).unwrap_err().message;
    assert!(refused(branch(&daemon, "gone")).contains("gone"));
    assert!(refused(branch(&daemon, "main")).contains("main"));
    let elsewhere = ItemRef::of_pull_request(ADDRESS.replace("repo", "other"), "fix/login");
    assert!(refused(elsewhere).contains("open project"));
    let read = process(&daemon.host, &Authority::default(), Request::Read).unwrap();
    assert!(read.entries.is_empty());
}

/// Nobody has to read the queue for it: the pull request's page would offer to
/// queue the work again until then.
#[test]
fn the_pull_request_a_run_opened_last_is_noted_as_github_is_read() {
    let daemon = Daemon::new();
    let repository = daemon.repository();
    list(&daemon.work, &repository, Vec::new());
    let registry = daemon.host.services().execution_registry().unwrap();
    registry
        .lock()
        .unwrap()
        .mark_for_steward(&[branch(&daemon, "fix/login")], Mode::Soft, now_unix_ms())
        .unwrap();
    // A run has it.
    rusqlite::Connection::open(daemon.root.join("registry.sqlite3"))
        .unwrap()
        .execute(
            "UPDATE automation_steward_queue SET state = 'running', firing = ?1",
            [uuid::Uuid::new_v4().to_string()],
        )
        .unwrap();
    let noted = || {
        let queue = registry.lock().unwrap().steward_queue().unwrap();
        queue.entries[0].item.pull_request.clone()
    };
    // Without one, the watcher heeds the update lock of whoever runs the test.
    let seal = Arc::new(Seal::new([7; 32]));
    daemon.host.services().set_mailbox_seal(Some(seal));
    let _courier = Courier::start(&daemon.host).unwrap();
    let _watching = merges::start(&daemon.host).unwrap();
    assert_eq!(noted(), None);

    let mut listing = forge::Snapshot::clone(
        daemon.work.shared().projects[&repository]
            .snapshot
            .as_ref()
            .unwrap(),
    );
    for number in [9, 10] {
        listing.pull_requests = vec![unmerged(number, "me", "fix/login")];
        let mut shared = daemon.work.shared();
        let tracked = shared.projects.get_mut(&repository).unwrap();
        tracked.poll_requested = true;
        drop(shared);
        daemon
            .work
            .forge_tick(&mut tickets::Memory::default(), |_, _, _, _| {
                forge::Outcome::Synced(listing.clone())
            });
        let address = format!("https://github.com/me/repo/pull/{number}");
        let deadline = Instant::now() + Duration::from_secs(10);
        while noted().as_ref() != Some(&address) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(noted(), Some(address));
    }
}

#[test]
fn what_github_said_a_while_ago_is_asked_again_before_a_run() {
    const RECENT: Duration = Duration::from_secs(120);
    let daemon = Daemon::new();
    let repository = daemon.repository();
    let read = |forge: Forge| {
        {
            let mut shared = daemon.work.shared();
            let tracked = shared.projects.get_mut(&repository).unwrap();
            tracked.forge = forge;
            tracked.poll_requested = false;
        }
        let read = daemon.work.last_read(&daemon.host, &repository, RECENT);
        let asked = daemon.work.shared().projects[&repository].poll_requested;
        (read.unwrap().1, asked)
    };
    let synced = |ago_ms: u64, error: Option<&str>| Forge::Synced {
        at_unix_ms: now_unix_ms() - ago_ms,
        error: error.map(Into::into),
    };
    assert_eq!(read(synced(1_000, None)), (true, false));
    assert_eq!(read(synced(600_000, None)), (false, true));
    // The poller backs off by itself.
    assert_eq!(read(synced(600_000, Some("Offline"))), (true, false));
    assert_eq!(read(Forge::NotGitHub), (true, false));
}

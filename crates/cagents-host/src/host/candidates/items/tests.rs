use std::{
    ffi::OsStr,
    os::unix::{ffi::OsStrExt, net::UnixStream},
    path::PathBuf,
    sync::{Arc, Weak},
};

use uuid::Uuid;

use super::*;
use crate::{
    agent_execution::Presenter,
    candidates::{
        MAX_TEXT_BYTES,
        items::{Lines, Side, Spot},
    },
    control::{ControlClient, ControlError},
    host::{
        candidates::tests::{close_shell, fixture, hosted_shell},
        client, work,
    },
    terminal_ipc::ProtocolErrorCode,
};

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NEXT_HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// A daemon, and what the person does with the items of its board.
struct Desk {
    temp: tempfile::TempDir,
    host: SharedHost,
    project: PathBuf,
}

impl Desk {
    fn new() -> Self {
        let (temp, host, repo, _) = fixture();
        host.services()
            .set_work(Some(work::Handle::idle(Weak::new())));
        Self {
            temp,
            host,
            project: repo.join(".git"),
        }
    }

    fn candidates(&self) -> Handle {
        self.host.services().candidates().unwrap()
    }

    fn restart(&self) {
        let store = self.temp.path().join("candidates.sqlite3");
        self.host
            .services()
            .set_candidates(Some(Handle::at(&store).unwrap()));
    }

    /// Has the board know these pull requests of `me/repo`.
    fn pull_requests(&self, states: &[(u32, &str)]) {
        let pull_requests = states
            .iter()
            .map(|(number, state)| {
                serde_json::from_value(serde_json::json!({
                    "number": number,
                    "title": "Fix",
                    "state": state,
                    "isDraft": false,
                    "headRefName": "fix",
                    "headRefOid": HEAD,
                    "baseRefName": "main",
                    "updatedAt": "2026-10-01T00:00:00Z",
                    "url": url(*number),
                }))
                .unwrap()
            })
            .collect();
        let board = self.host.services().work().unwrap();
        board.set_pull_requests(&self.project, pull_requests);
    }

    fn branch(&self, name: &str) -> ItemRef {
        ItemRef {
            project: self.project.clone(),
            key: ItemKey::Branch(name.into()),
            pull_request: None,
        }
    }

    /// The branch `fix`, with its work in a pull request.
    fn pull_request(&self, number: u32) -> ItemRef {
        ItemRef {
            pull_request: Some(url(number)),
            ..self.branch("fix")
        }
    }

    fn ask(&self, request: ItemRequest) -> Result<ItemRecord, ProtocolError> {
        let mut records =
            self.candidates()
                .process_items(&self.host, Authority::default(), request)?;
        assert_eq!(records.len(), 1);
        Ok(records.remove(0))
    }

    fn record(&self, item: &ItemRef) -> ItemRecord {
        let items = vec![item.clone()];
        self.ask(ItemRequest::Read { items }).unwrap()
    }

    fn comments(&self, item: &ItemRef) -> Vec<String> {
        let comments = self.record(item).comments;
        comments.into_iter().map(|comment| comment.text).collect()
    }

    fn comment(&self, item: &ItemRef, text: &str) -> Uuid {
        let id = Uuid::new_v4();
        self.ask(comment(item, id, text)).unwrap();
        id
    }

    fn look(&self, item: &ItemRef, head: &str) -> Look {
        let request = ItemRequest::Seen {
            item: item.clone(),
            head: Some(head.into()),
        };
        self.ask(request).unwrap().seen.unwrap()
    }

    fn revision(&self) -> u64 {
        self.candidates().store().revision()
    }
}

fn url(number: u32) -> String {
    format!("https://github.com/me/repo/pull/{number}")
}

fn comment(item: &ItemRef, id: Uuid, text: &str) -> ItemRequest {
    ItemRequest::Comment {
        item: item.clone(),
        id,
        text: text.into(),
        place: None,
    }
}

#[test]
fn a_comment_follows_its_branch_into_a_pull_request_and_outlives_the_branch() {
    let desk = Desk::new();
    desk.comment(&desk.branch("fix"), "Before");
    let opened = desk.pull_request(7);
    assert_eq!(desk.comments(&opened), ["Before"]);
    desk.comment(&opened, "After");

    let other_project = ItemRef {
        project: "/other/.git".into(),
        key: ItemKey::Worktree("/other/tree".into()),
        pull_request: Some("https://GitHub.com/Me/Repo/pull/7/".into()),
    };
    let no_project = ItemRef {
        project: PathBuf::new(),
        ..opened.clone()
    };
    desk.comment(&other_project, "Elsewhere");
    desk.restart();
    for item in [&opened, &other_project, &no_project] {
        assert_eq!(desk.comments(item), ["Before", "After", "Elsewhere"]);
    }
    assert!(desk.comments(&desk.branch("other")).is_empty());
}

#[test]
fn a_branch_used_again_after_its_merge_starts_afresh() {
    let desk = Desk::new();
    let merged = desk.pull_request(7);
    desk.comment(&merged, "First");
    desk.look(&merged, HEAD);
    desk.pull_requests(&[(7, "MERGED")]);

    let again = desk.branch("fix");
    assert_eq!(desk.record(&again), ItemRecord::default());
    desk.comment(&again, "Second");
    let look = desk.look(&again, NEXT_HEAD);
    // Whatever is done on the merged one's page is not about the new work.
    desk.comment(&merged, "Late");
    desk.look(&merged, HEAD);
    assert_eq!(desk.comments(&again), ["Second"]);
    assert_eq!(desk.record(&again).seen, Some(look.clone()));

    desk.pull_requests(&[(8, "OPEN"), (7, "MERGED")]);
    let opened = desk.pull_request(8);
    assert_eq!(desk.comments(&opened), ["Second"]);
    assert_eq!(desk.record(&opened).seen, Some(look));
    desk.comment(&opened, "Third");
    assert_eq!(desk.comments(&opened), ["Second", "Third"]);
    assert_eq!(desk.comments(&merged), ["First", "Late"]);
}

#[test]
fn a_pull_request_opened_in_place_of_a_closed_one_keeps_its_comments() {
    let desk = Desk::new();
    desk.comment(&desk.pull_request(7), "Kept");
    desk.pull_requests(&[(8, "OPEN"), (7, "CLOSED")]);
    assert_eq!(desk.comments(&desk.pull_request(8)), ["Kept"]);
}

#[test]
fn pull_requests_of_no_project_here_are_kept_apart() {
    let desk = Desk::new();
    let of = |pull_request| ItemRef {
        project: PathBuf::new(),
        pull_request,
        ..desk.branch("fix")
    };
    let [seven, eight] = [7, 8].map(|number| of(Some(url(number))));
    desk.comment(&seven, "Seven");
    desk.look(&seven, HEAD);
    assert_eq!(desk.record(&eight), ItemRecord::default());
    let nameless = desk.ask(ItemRequest::Read {
        items: vec![of(None)],
    });
    assert_eq!(
        nameless.unwrap_err().code,
        ProtocolErrorCode::InvalidRequest
    );
}

#[test]
fn a_look_counts_wherever_the_work_is_shown() {
    let desk = Desk::new();
    let (branch, opened) = (desk.branch("fix"), desk.pull_request(7));
    assert_eq!(desk.record(&branch).seen, None);
    let look = desk.look(&branch, HEAD);
    assert_eq!(look.head.as_deref(), Some(HEAD));
    assert_eq!(desk.record(&opened).seen, Some(look));

    let look = desk.look(&opened, NEXT_HEAD);
    assert_eq!(look.head.as_deref(), Some(NEXT_HEAD));
    desk.restart();
    let other_project = ItemRef {
        project: "/other/.git".into(),
        ..opened.clone()
    };
    for item in [&opened, &other_project] {
        assert_eq!(desk.record(item).seen, Some(look.clone()));
    }
    assert_eq!(desk.record(&desk.branch("other")).seen, None);
}

#[test]
fn a_repeated_request_changes_nothing() {
    let desk = Desk::new();
    let item = desk.branch("fix");
    let id = desk.comment(&item, "Why?");
    let kept = desk.record(&item);
    let revision = desk.revision();
    assert_eq!(desk.ask(comment(&item, id, "Why?")).unwrap(), kept);
    // The ID can't come to name a second comment.
    assert!(desk.ask(comment(&item, id, "What?")).is_err());
    let other = desk.branch("other");
    assert!(desk.ask(comment(&other, id, "Why?")).is_err());

    let reword = |text: &str| ItemRequest::Reword {
        item: item.clone(),
        id,
        text: text.into(),
    };
    assert_eq!(desk.ask(reword("Why?")).unwrap(), kept);
    assert_eq!(desk.revision(), revision);
    let reworded = desk.ask(reword("Why now?")).unwrap();
    let mut expected = kept;
    expected.comments[0].text = "Why now?".into();
    assert_eq!(reworded, expected);

    let remove = ItemRequest::Remove {
        item: item.clone(),
        id,
    };
    let gone = desk.ask(remove.clone()).unwrap();
    assert_eq!(gone, ItemRecord::default());
    let revision = desk.revision();
    assert_eq!(desk.ask(remove).unwrap(), gone);
    assert_eq!(desk.ask(comment(&item, id, "Why?")).unwrap(), gone);
    assert!(desk.ask(reword("Why?")).is_err());
    assert_eq!(desk.revision(), revision);
}

#[test]
fn a_comment_keeps_its_place_and_a_bounded_quote() {
    let desk = Desk::new();
    let item = desk.branch("fix");
    let file = |path: &str, first, last, quote: &str, commit: &str| Place::File {
        path: path.into(),
        lines: Some(Lines {
            side: Side::New,
            first,
            last,
            quote: Some(quote.into()),
        }),
        commit: Some(commit.into()),
    };
    let picture = |address: &str, description: &str, across, down| Place::Picture {
        address: address.into(),
        description: Some(description.into()),
        spot: Some(Spot { across, down }),
    };
    let comment_on = |place: Place| {
        desk.ask(ItemRequest::Comment {
            item: item.clone(),
            id: Uuid::new_v4(),
            text: "Why?".into(),
            place: Some(place),
        })
    };
    let long = format!("x\0{}", "é".repeat(MAX_QUOTE_BYTES));
    let kept = format!("x{}", "é".repeat(MAX_QUOTE_BYTES / 2 - 1));
    let address = "https://github.com/me/repo/after.png";
    comment_on(file("src/quota.rs", 41, 42, &long, HEAD)).unwrap();
    let record = comment_on(picture(address, &long, 0, 100)).unwrap();
    let places: Vec<_> = record.comments.iter().map(|it| it.place.clone()).collect();
    assert_eq!(
        places,
        [
            Some(file("src/quota.rs", 41, 42, &kept, HEAD)),
            Some(picture(address, &kept, 0, 100))
        ]
    );

    for refused in [
        file("", 1, 1, "", HEAD),
        file("/etc/passwd", 1, 1, "", HEAD),
        file("../other", 1, 1, "", HEAD),
        file("src/quota.rs", 0, 1, "", HEAD),
        file("src/quota.rs", 2, 1, "", HEAD),
        file("src/quota.rs", 1, 1, "", "aaaaaaa"),
        picture(" ", "", 0, 0),
        picture("a\nb", "", 0, 0),
        picture(address, "", 101, 0),
        picture(address, "", 0, 101),
        Place::Other,
    ] {
        assert!(comment_on(refused.clone()).is_err(), "{refused:?}");
    }
    assert_eq!(desk.record(&item), record);
}

#[test]
fn an_item_needs_a_name_that_finds_it_again() {
    let desk = Desk::new();
    let revision = desk.revision();
    let item = desk.branch("fix");
    for key in [
        ItemKey::Branch(String::new()),
        ItemKey::Branch("a\0b".into()),
        ItemKey::Worktree("relative".into()),
        ItemKey::Worktree(OsStr::from_bytes(b"/tree-\xff").into()),
    ] {
        let item = ItemRef {
            key,
            ..item.clone()
        };
        assert!(
            desk.ask(comment(&item, Uuid::new_v4(), "Why?")).is_err(),
            "{item:?}"
        );
    }
    let relative = ItemRef {
        project: "repo/.git".into(),
        ..item.clone()
    };
    let no_pull_request = ItemRef {
        pull_request: Some("https://github.com/me/repo/issues/7".into()),
        ..item.clone()
    };
    for item in [relative, no_pull_request] {
        assert!(desk.ask(comment(&item, Uuid::new_v4(), "Why?")).is_err());
    }
    for (id, text) in [(Uuid::nil(), "Why?"), (Uuid::new_v4(), "  \n")] {
        assert!(desk.ask(comment(&item, id, text)).is_err());
    }
    assert_eq!(desk.revision(), revision);

    let read = |count| {
        let items = vec![item.clone(); count];
        desk.candidates().read_items(&desk.host, &items)
    };
    let most = usize::from(MAX_LIMIT);
    assert_eq!(read(most).unwrap().len(), most);
    assert!(read(most + 1).is_err());
}

#[test]
fn an_item_with_no_room_for_another_comment_still_lets_go_of_one() {
    let desk = Desk::new();
    let item = desk.branch("fix");
    let text = "x".repeat(MAX_TEXT_BYTES);
    let keep = || {
        let id = Uuid::new_v4();
        desk.ask(comment(&item, id, &text)).map(|_| id)
    };
    let first = keep().unwrap();
    let kept = 1 + std::iter::repeat_with(&keep)
        .take_while(Result::is_ok)
        .take(100)
        .count();
    assert!((20..100).contains(&kept), "{kept} comments");
    assert_eq!(desk.record(&item).comments.len(), kept);
    // Another item has its own room.
    desk.comment(&desk.branch("other"), &text);

    let remove = ItemRequest::Remove {
        item: item.clone(),
        id: first,
    };
    desk.ask(remove).unwrap();
    keep().unwrap();
}

/// An agent reads what the person did but can't speak for them, whether it
/// shows whose session it is in or not.
#[test]
fn only_the_person_writes() {
    let (temp, host, _repo, worktree) = fixture();
    let registry = temp.path().join("model.sqlite3");
    let (shell, authority) = hosted_shell(&host, &worktree, &registry);
    let from_the_shell = |person| {
        let mut authority = authority.clone();
        authority.presented_by(Arc::new(Presenter {
            terminal: shell,
            agents: Vec::new(),
            root_is_agent: false,
            person,
        }));
        authority
    };
    let item = ItemRef {
        project: worktree,
        key: ItemKey::Branch("fix".into()),
        pull_request: None,
    };
    let id = Uuid::new_v4();
    let writes = [
        comment(&item, id, "Why?"),
        ItemRequest::Reword {
            item: item.clone(),
            id,
            text: "What?".into(),
        },
        ItemRequest::Seen {
            item: item.clone(),
            head: None,
        },
        ItemRequest::Remove {
            item: item.clone(),
            id,
        },
    ];
    let read = ItemRequest::Read { items: vec![item] };
    let candidates = host.services().candidates().unwrap();
    for write in writes.clone() {
        let refused = candidates.process_items(&host, from_the_shell(false), write);
        assert_eq!(
            refused.unwrap_err().code,
            ProtocolErrorCode::PermissionDenied
        );
    }

    // The same from a process of a hosted session that doesn't.
    const PEER: crate::host::state::ClientId = 9;
    let (stream, peer) = UnixStream::pair().unwrap();
    let daemon = {
        let host = Arc::clone(&host);
        std::thread::spawn(move || client::serve_fixture_user(peer, PEER, host))
    };
    let mut client = ControlClient::from_stream(stream).unwrap();
    let mut ask =
        |request: &ItemRequest| client.candidate_items(Authority::default(), request.clone());
    assert_eq!(ask(&writes[0]).unwrap().unwrap()[0].comments.len(), 1);
    host.lock()
        .unwrap()
        .record_client_peer(PEER, None, true, None);
    for write in &writes {
        let refused = ask(write).unwrap_err();
        assert!(
            matches!(
                refused,
                ControlError::Remote {
                    code: ProtocolErrorCode::PermissionDenied,
                    ..
                }
            ),
            "{refused}"
        );
    }
    let kept = ask(&read).unwrap().unwrap();
    assert_eq!(kept[0].comments[0].text, "Why?");
    drop(client);
    daemon.join().unwrap();

    assert_eq!(
        candidates
            .process_items(&host, from_the_shell(false), read)
            .unwrap(),
        kept
    );
    let [_, _, _, remove] = writes;
    let after = candidates
        .process_items(&host, from_the_shell(true), remove)
        .unwrap();
    assert_eq!(after, [ItemRecord::default()]);
    close_shell(&host, shell);
}

use std::{
    ffi::OsStr,
    os::unix::{ffi::OsStrExt, net::UnixStream},
    path::PathBuf,
    sync::Arc,
};

use uuid::Uuid;

use super::*;
use crate::{
    agent_execution::Presenter,
    candidates::{
        MAX_TEXT_BYTES,
        items::{GivenComment, Lines, Side, Spot},
    },
    control::{ControlClient, ControlError},
    host::candidates::tests::{act_line, acts, as_agent, close_shell, fixture, hosted_shell},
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
        self.look_at(item, head, None)
    }

    fn look_at(&self, item: &ItemRef, head: &str, at_unix_ms: Option<u64>) -> Look {
        let request = ItemRequest::Seen {
            item: item.clone(),
            head: Some(head.into()),
            at_unix_ms,
        };
        self.ask(request).unwrap().seen.unwrap()
    }

    fn remove(&self, item: &ItemRef, id: Uuid, revision: u32) -> Result<ItemRecord, ProtocolError> {
        self.ask(ItemRequest::Remove {
            item: item.clone(),
            id,
            revision,
        })
    }

    /// GitHub answers that each pull request was opened from its branch and
    /// was open until then.
    fn learn(&self, opened: &[(&str, u32, u64)]) {
        let mut from = OpenedFrom::new();
        for (name, number, until_unix_ms) in opened {
            let key = PullRequestKey::from_url(&url(*number)).unwrap();
            from.entry(format!("branch:{name}"))
                .or_default()
                .push(Opened {
                    canonical: key.canonical(),
                    until_unix_ms: *until_unix_ms,
                });
        }
        self.candidates()
            .tie_items(&self.host, &self.project, || from)
            .unwrap();
    }

    /// Every item that has comments, with what they say.
    fn commented(&self) -> Vec<(ItemRef, Vec<String>)> {
        self.waiting(None)
            .into_iter()
            .map(|record| {
                let says = record.comments.into_iter().map(|comment| comment.text);
                (record.item.unwrap(), says.collect())
            })
            .collect()
    }

    fn waiting(&self, after: Option<ItemRef>) -> Vec<ItemRecord> {
        self.candidates()
            .process_items(
                &self.host,
                Authority::default(),
                ItemRequest::Waiting { after },
            )
            .unwrap()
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
        head: None,
    }
}

#[test]
fn a_comment_follows_its_branch_into_a_pull_request_and_outlives_the_branch() {
    let desk = Desk::new();
    desk.comment(&desk.branch("fix"), "Before");
    let opened = desk.pull_request(7);
    assert_eq!(desk.comments(&opened), ["Before"]);
    desk.learn(&[("fix", 7, u64::MAX)]);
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

/// A comment nobody took up yet is not lost because its pull request merged or
/// was closed for another, and says which one it was about.
#[test]
fn a_comment_stays_with_its_branch_whatever_becomes_of_its_pull_request() {
    let desk = Desk::new();
    let first = desk.pull_request(7);
    desk.comment(&first, "First");
    let look = desk.look(&first, HEAD);
    let shown = |item: &ItemRef| {
        let record = desk.record(item);
        let comments: Vec<_> = record
            .comments
            .into_iter()
            .map(|comment| (comment.text, comment.pull_request))
            .collect();
        (comments, record.seen)
    };
    let of = |text: &str, number: Option<u32>| (text.to_owned(), number.map(url));

    // The branch went on after the merge, so its work is in none.
    let again = desk.branch("fix");
    assert_eq!(shown(&again), (vec![of("First", Some(7))], Some(look)));
    desk.comment(&again, "Second");

    let second = desk.pull_request(8);
    desk.learn(&[("fix", 7, 1), ("fix", 8, u64::MAX)]);
    let look = desk.look(&second, NEXT_HEAD);
    desk.comment(&second, "Third");
    assert_eq!(
        shown(&second),
        (
            vec![
                of("First", Some(7)),
                of("Second", Some(8)),
                of("Third", Some(8))
            ],
            Some(look.clone())
        )
    );
    assert_eq!(shown(&again).1, Some(look));
    let elsewhere = ItemRef {
        project: "/other/.git".into(),
        ..second
    };
    assert_eq!(
        shown(&elsewhere).0,
        [of("Second", Some(8)), of("Third", Some(8))],
        "the second one's are known by it"
    );
}

/// A worktree can be used for other work next, so what was left on it goes to
/// no branch it gets later. It is still listed.
#[test]
fn what_was_done_with_a_worktree_stays_with_it() {
    let desk = Desk::new();
    let detached = ItemRef {
        key: ItemKey::Worktree("/worktrees/tree".into()),
        ..desk.branch("fix")
    };
    let id = Uuid::new_v4();
    let request = ItemRequest::Comment {
        item: detached.clone(),
        id,
        text: "Early".into(),
        place: None,
        head: Some(HEAD.into()),
    };
    let kept = desk.ask(request).unwrap().comments.remove(0);
    assert_eq!(kept.head.as_deref(), Some(HEAD), "what it held then");
    desk.learn(&[("fix", 7, u64::MAX)]);
    assert!(desk.comments(&desk.pull_request(7)).is_empty());
    assert_eq!(desk.commented(), [(detached, vec!["Early".to_owned()])]);
}

/// Two pull requests can come from branches of the same name, one of them in
/// a fork, and a finished one's branch can go on to other work.
#[test]
fn a_pull_request_named_by_itself_has_only_its_own() {
    let desk = Desk::new();
    let page = |number| ItemRef::of_pull_request(url(number), "fix");
    desk.comment(&page(12), "Theirs");
    desk.comment(&desk.pull_request(13), "Mine");
    desk.comment(&desk.branch("fix"), "Next");
    desk.look(&page(12), HEAD);

    assert_eq!(desk.comments(&page(12)), ["Theirs"]);
    assert_eq!(desk.comments(&page(13)), ["Mine"]);
    assert_eq!(desk.record(&page(13)).seen, None);
    assert_eq!(desk.comments(&desk.pull_request(13)), ["Mine", "Next"]);
    // The board shows what was left on the page.
    assert!(desk.record(&desk.pull_request(12)).seen.is_some());
    assert!(
        desk.comments(&desk.pull_request(12))
            .contains(&"Theirs".to_owned())
    );
}

/// Of the pull requests one branch name had, a comment is about the first
/// that was still open after it was left.
#[test]
fn a_comment_is_about_the_pull_request_its_branch_got_next() {
    let desk = Desk::new();
    desk.comment(&desk.branch("fix"), "Why?");
    let at = desk.record(&desk.branch("fix")).comments[0].at_unix_ms;
    // Finished before it, or not known to be open after it.
    desk.learn(&[("fix", 6, at - 1), ("fix", 7, at)]);
    desk.learn(&[("other", 5, u64::MAX)]);
    assert_eq!(desk.commented()[0].0.pull_request, None);

    // The seventh merged and its branch went to other work since.
    desk.learn(&[("fix", 6, at - 1), ("fix", 7, at + 1), ("fix", 8, u64::MAX)]);
    let elsewhere = |number| ItemRef {
        project: "/other/.git".into(),
        ..desk.pull_request(number)
    };
    assert_eq!(desk.comments(&elsewhere(7)), ["Why?"]);
    assert!(desk.comments(&elsewhere(8)).is_empty());
    let shown = desk.record(&desk.pull_request(8)).comments;
    assert_eq!(shown[0].pull_request, Some(url(7)));
    // What is settled stays.
    desk.learn(&[("fix", 8, u64::MAX)]);
    assert_eq!(desk.comments(&elsewhere(7)), ["Why?"]);
}

/// A branch leaves the board once its pull request is finished, and what is
/// left on it can still be found.
#[test]
fn every_item_with_comments_can_be_listed() {
    let desk = Desk::new();
    assert!(desk.commented().is_empty());
    let no_project = ItemRef {
        project: PathBuf::new(),
        ..desk.pull_request(9)
    };
    let detached = ItemRef {
        key: ItemKey::Worktree("/tree".into()),
        ..desk.branch("fix")
    };
    let gone = desk.comment(&desk.branch("empty"), "Never mind");
    desk.remove(&desk.branch("empty"), gone, 0).unwrap();
    let items = [
        no_project,
        desk.branch("fix"),
        desk.pull_request(7),
        desk.branch("other"),
        detached,
    ];
    for item in &items {
        desk.comment(item, "One");
        desk.comment(item, "Two");
    }
    desk.look(&items[1], HEAD);
    desk.restart();
    let two = || vec!["One".to_owned(), "Two".to_owned()];
    assert_eq!(
        desk.commented(),
        items.clone().map(|item| (item, two())).to_vec()
    );
    for (at, item) in items.iter().enumerate() {
        assert_eq!(
            desk.waiting(Some(item.clone())).len(),
            items.len() - at - 1,
            "{item:?}"
        );
        assert!(desk.comments(item).len() >= 2, "each names what it lists");
    }

    // An answer holds whole items, and one at least.
    let store = desk.candidates();
    let page = |after: Option<&Subject>, items, bytes| {
        let page = store.store().waiting_items(after, items, bytes);
        page.unwrap()
            .iter()
            .map(|record| record.comments.len())
            .collect::<Vec<_>>()
    };
    assert_eq!(page(None, 2, usize::MAX), [2, 2]);
    assert_eq!(page(None, 100, 1), [2]);
    let first = subject(&items[0]).unwrap();
    assert_eq!(page(Some(&first), 100, 1), [2]);
}

/// Two messages can hold the same comment, and it can be changed while one is
/// sent. It is the first one's, and what nobody was told keeps waiting.
#[test]
fn a_given_comment_waits_again_only_once_it_says_something_new() {
    let desk = Desk::new();
    let item = desk.pull_request(7);
    let [one, two] = ["One", "Two"].map(|text| desk.comment(&item, text));
    let give = |session: u128, comments: &[(Uuid, u32)]| {
        let comments = comments
            .iter()
            .map(|(id, revision)| GivenComment {
                id: *id,
                revision: *revision,
            })
            .collect();
        let request = ItemRequest::Give {
            comments,
            session: Some(Uuid::from_u128(session).into()),
        };
        let answer = desk
            .candidates()
            .process_items(&desk.host, Authority::default(), request);
        assert_eq!(answer.unwrap(), []);
    };
    let given = |id: Uuid| {
        let comments = desk.record(&item).comments;
        let comment = comments.into_iter().find(|it| it.id == id).unwrap();
        let to = comment.given.and_then(|given| given.session);
        (
            to.map(|session| Uuid::from(session).as_u128()),
            comment.waits(),
        )
    };
    let reword = |id, revision, text: &str| {
        desk.ask(ItemRequest::Reword {
            item: item.clone(),
            id,
            revision,
            text: text.into(),
        })
        .unwrap();
    };

    // The second comment is changed before the message with it is accepted.
    reword(two, 0, "Two, but");
    give(1, &[(one, 0), (two, 0), (Uuid::new_v4(), 0)]);
    assert_eq!(given(one), (Some(1), false));
    assert_eq!(given(two), (None, true));
    assert_eq!(desk.commented()[0].1, ["Two, but"]);

    // Another message with both, and the first one's request again.
    give(2, &[(one, 0), (two, 1)]);
    let revision = desk.revision();
    give(1, &[(one, 0), (two, 0)]);
    assert_eq!(desk.revision(), revision);
    assert_eq!(given(one), (Some(1), false));
    assert_eq!(given(two), (Some(2), false));
    assert!(desk.commented().is_empty());
    // Dealt with there, so the next pull request shows neither.
    assert!(desk.comments(&desk.pull_request(8)).is_empty());

    // Changed after it was given, it waits just as if changed before.
    reword(one, 0, "One more");
    desk.restart();
    assert_eq!(given(one), (Some(1), true));
    assert_eq!(desk.comments(&desk.pull_request(8)), ["One more"]);
    give(3, &[(one, 1)]);
    assert_eq!(given(one), (Some(3), false));
    desk.remove(&item, one, 1).unwrap();
    assert_eq!(desk.comments(&item), ["Two, but"]);
}

/// What can't be read, as after a downgrade or damage, costs only itself.
#[test]
fn a_damaged_comment_leaves_the_others_and_what_it_says() {
    let desk = Desk::new();
    let item = desk.branch("fix");
    desk.comment(&item, "One");
    desk.comment(&item, "Two");
    desk.candidates()
        .store()
        .connection()
        .execute(
            "UPDATE item_comments SET place='{\"kind\":\"file\"' WHERE text='One'",
            [],
        )
        .unwrap();
    let comments = desk.record(&item).comments;
    assert_eq!(comments[0].text, "One");
    assert_eq!(comments[0].place, Some(Place::Other));
    assert_eq!(comments[1].place, None);
    assert_eq!(desk.commented()[0].1, ["One", "Two"]);

    desk.candidates()
        .store()
        .connection()
        .execute("UPDATE item_comments SET id='?' WHERE text='One'", [])
        .unwrap();
    assert_eq!(desk.comments(&item), ["Two"]);
    assert_eq!(desk.commented()[0].1, ["Two"]);

    // Nor can one be asked for what comes after an item it doesn't name.
    for damage in ["pull_request='x'", "pull_request='a#b'", "project='repo'"] {
        let left = desk.comment(&desk.branch("zone"), "Three");
        desk.candidates()
            .store()
            .connection()
            .execute(
                &format!("UPDATE item_comments SET {damage} WHERE id=?1"),
                [left.to_string()],
            )
            .unwrap();
        assert_eq!(desk.commented(), [(item.clone(), vec!["Two".to_owned()])]);
    }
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

    // One that arrives late doesn't undo a later one, nor count as to come.
    assert_eq!(desk.look_at(&opened, HEAD, Some(1)), look);
    let ahead = desk.look_at(&opened, HEAD, Some(u64::MAX));
    assert_eq!(ahead.head.as_deref(), Some(HEAD));
    assert!((look.at_unix_ms..=now_ms()).contains(&ahead.at_unix_ms));
    let early = desk.branch("early");
    assert_eq!(desk.look_at(&early, HEAD, Some(1)).at_unix_ms, 1);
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

    let reword = |revision, text: &str| ItemRequest::Reword {
        item: item.clone(),
        id,
        revision,
        text: text.into(),
    };
    assert_eq!(desk.ask(reword(0, "Why?")).unwrap(), kept);
    assert_eq!(desk.revision(), revision);
    let mut expected = kept;
    expected.comments[0].text = "Why now?".into();
    expected.comments[0].revision = 1;
    for _ in 0..2 {
        let reworded = desk.ask(reword(0, "Why now?")).unwrap();
        assert_eq!(reworded, expected);
    }
    // Neither one made from what it said before undoes that, nor a removal.
    assert!(desk.ask(reword(0, "Who?")).is_err());
    assert!(desk.remove(&item, id, 0).is_err());
    assert_eq!(desk.ask(comment(&item, id, "Why?")).unwrap(), expected);
    assert_eq!(desk.record(&item), expected);
    // Not even when it came to say the same again.
    expected.comments[0].text = "Why?".into();
    expected.comments[0].revision = 2;
    assert_eq!(desk.ask(reword(1, "Why?")).unwrap(), expected);
    assert!(desk.ask(reword(0, "Why now?")).is_err());
    assert_eq!(desk.record(&item), expected);

    let gone = desk.remove(&item, id, 2).unwrap();
    assert_eq!(gone, ItemRecord::default());
    let revision = desk.revision();
    assert_eq!(desk.remove(&item, id, 2).unwrap(), gone);
    assert_eq!(desk.ask(comment(&item, id, "Why?")).unwrap(), gone);
    assert!(desk.ask(reword(2, "Why now?")).is_err());
    assert_eq!(desk.revision(), revision);

    // The comment can arrive after the request that takes it back.
    let id = Uuid::new_v4();
    assert_eq!(desk.remove(&item, id, 0).unwrap(), gone);
    assert_eq!(desk.ask(comment(&item, id, "Why?")).unwrap(), gone);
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
            head: Some(HEAD.into()),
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
        desk.candidates().read_items(&items)
    };
    let most = MAX_ITEMS;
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

    desk.remove(&item, first, 0).unwrap();
    keep().unwrap();
}

/// An agent reads what the person did but can't speak for them, whether it
/// shows whose session it is in or not.
#[test]
fn sessions_with_limited_approvals_only_read() {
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
            revision: 0,
            text: "What?".into(),
        },
        ItemRequest::Seen {
            item: item.clone(),
            head: None,
            at_unix_ms: None,
        },
        ItemRequest::Give {
            comments: vec![GivenComment { id, revision: 0 }],
            session: None,
        },
        ItemRequest::Remove {
            item: item.clone(),
            id,
            revision: 0,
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
    let [_, _, _, _, remove] = writes;
    let after = candidates
        .process_items(&host, from_the_shell(true), remove)
        .unwrap();
    assert_eq!(after, [ItemRecord::default()]);
    close_shell(&host, shell);
}

/// An agent with Full approvals keeps comments in its own name, beside the
/// person's, and doesn't look at the work for them.
#[test]
fn a_full_agents_comments_name_its_session() {
    let desk = Desk::new();
    let registry = desk.temp.path().join("model.sqlite3");
    let (shell, authority) = hosted_shell(&desk.host, desk.temp.path(), &registry);
    let full = as_agent(&authority, shell, true);
    let limited = as_agent(&authority, shell, false);
    let item = desk.branch("fix");
    let ask = |authority: &Authority, request: ItemRequest| {
        desk.candidates()
            .process_items(&desk.host, authority.clone(), request)
    };
    let by = |id: Uuid| {
        let comments = desk.record(&item).comments;
        let comment = comments.into_iter().find(|comment| comment.id == id);
        comment.unwrap().by
    };
    let reword = |id, revision| ItemRequest::Reword {
        item: item.clone(),
        id,
        revision,
        text: format!("Take {revision}"),
    };

    let (theirs, person) = (Uuid::new_v4(), desk.comment(&item, "Mine"));
    ask(&full, comment(&item, theirs, "Why?")).unwrap();
    assert_eq!((by(theirs), by(person)), (Some(shell), None));
    assert_eq!(desk.waiting(None)[0].comments[1].by, Some(shell));

    // Whoever says it anew, the words are theirs.
    let log = acts(|| {
        ask(&full, reword(theirs, 0)).unwrap();
    });
    assert!(log.is_empty(), "its own to change: {log:?}");
    ask(&Authority::default(), reword(theirs, 1)).unwrap();
    let log = acts(|| {
        ask(&full, reword(person, 0)).unwrap();
    });
    assert_eq!(log, [act_line("reword_comment", person, "done")]);
    assert_eq!((by(theirs), by(person)), (None, Some(shell)));

    let seen = ItemRequest::Seen {
        item: item.clone(),
        head: Some(HEAD.into()),
        at_unix_ms: None,
    };
    let refused = ask(&full, seen).unwrap_err();
    assert_eq!(refused.code, ProtocolErrorCode::PermissionDenied);
    assert!(
        refused.message.contains("what they have seen"),
        "{refused:?}"
    );
    assert_eq!(desk.record(&item).seen, None);

    let remove = |id| ItemRequest::Remove {
        item: item.clone(),
        id,
        revision: 1,
    };
    let refused = ask(&limited, remove(person)).unwrap_err();
    assert_eq!(refused.code, ProtocolErrorCode::PermissionDenied);
    let given = ItemRequest::Give {
        comments: vec![GivenComment {
            id: person,
            revision: 1,
        }],
        session: None,
    };
    let log = acts(|| {
        ask(&full, given).unwrap();
        ask(&full, remove(theirs)).unwrap_err();
        ask(&full, remove(person)).unwrap();
    });
    assert_eq!(
        log,
        [
            act_line("give_comments", person, "done"),
            act_line("remove_comment", theirs, "refused"),
            act_line("remove_comment", person, "done"),
        ]
    );
    assert_eq!(desk.comments(&item), ["Take 1"]);
    close_shell(&desk.host, shell);
    let ended = ask(&full, remove(theirs)).unwrap_err();
    assert_eq!(ended.code, ProtocolErrorCode::PermissionDenied);
}

#[test]
fn comments_kept_before_agents_wrote_any_are_the_persons() {
    let desk = Desk::new();
    let item = desk.branch("fix");
    desk.comment(&item, "Before");
    desk.candidates()
        .store()
        .connection()
        .execute_batch("ALTER TABLE item_comments DROP COLUMN by_session;")
        .unwrap();
    desk.restart();
    desk.comment(&item, "After");
    assert_eq!(desk.comments(&item), ["Before", "After"]);
    let comments = desk.record(&item).comments;
    assert!(comments.iter().all(|comment| comment.by.is_none()));
}

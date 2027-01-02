use cagents::{
    candidates::steward::{Taken, Taker},
    model::AgentId,
    work::ItemKey,
};
use uuid::Uuid;

use super::*;
use crate::mobile_bridge::board::{item_id, tests::Computer};

fn entry(item: ItemRef, state: State) -> Entry {
    let runs = state != State::Queued;
    Entry {
        id: Uuid::new_v4(),
        item,
        mode: Mode::Soft,
        state,
        queued_at_unix_ms: 1,
        finished_at_unix_ms: matches!(state, State::Done | State::Failed).then_some(2),
        automation: Some(Taker {
            id: Uuid::nil(),
            name: "Nightly".into(),
        }),
        firing: runs.then(Uuid::new_v4),
        agent: runs.then(AgentId::new),
        note: None,
        queued_by: None,
    }
}

/// An item another agent queued before this one.
fn ahead(item: &ItemRef) -> Entry {
    entry(
        ItemRef {
            key: ItemKey::Branch("ahead".into()),
            pull_request: None,
            ..item.clone()
        },
        State::Queued,
    )
}

/// What the daemon is asked besides reading, and what the phone hears, when
/// the queue is `before` and `after` a change.
fn answer(
    call: impl FnOnce(String) -> api::Call,
    before: impl FnOnce(&ItemRef) -> Vec<Entry>,
    after: impl FnOnce(&ItemRef) -> Result<Option<Queue>, ControlError>,
) -> (
    Option<steward::Request>,
    Result<api::Stewarding, api::Error>,
) {
    let computer = Computer::new();
    let item = computer.item();
    let subject = ItemRef::of(&item);
    let before = Queue {
        entries: before(&subject),
        ..Default::default()
    };
    let mut after = Some(after(&subject));
    let mut asked = None;
    let answer =
        Request::of(call(item_id(&item)))
            .unwrap()
            .answer(&computer.board(vec![item]), |request| match request {
                steward::Request::Read => Ok(Some(before.clone())),
                change => {
                    asked = Some(change);
                    after.take().expect("one change")
                }
            });
    (asked, answer.map(|reply| *reply.stewarding.unwrap()))
}

/// For a request that changes nothing, which `asked` then shows.
fn unchanged(_: &ItemRef) -> Result<Option<Queue>, ControlError> {
    Ok(None)
}

fn read(before: impl FnOnce(&ItemRef) -> Vec<Entry>) -> api::Stewarding {
    let (asked, said) = answer(|item| api::Call::ReadStewarding { item }, before, unchanged);
    assert_eq!(asked, None);
    said.unwrap()
}

#[test]
fn an_item_says_how_it_stands_in_the_queue_as_the_desktop_does() {
    let none = read(|item| vec![ahead(item)]);
    assert_eq!(
        none,
        api::Stewarding {
            can_mark: true,
            ..Default::default()
        }
    );

    let queued = read(|item| vec![ahead(item), entry(item.clone(), State::Queued)]);
    assert_eq!(queued.state, Some(api::StewardState::Queued));
    assert_eq!(queued.text, "Steward: Queued 2");
    assert_eq!(queued.notes, ["“Nightly” takes it when its turn comes"]);
    assert!(queued.can_remove && !queued.can_mark);

    let running = read(|item| vec![entry(item.clone(), State::Running)]);
    assert_eq!(running.state, Some(api::StewardState::Running));
    assert!(!running.can_remove && !running.can_mark);

    let failed = read(|item| {
        vec![Entry {
            note: Some("Its worktree is gone".into()),
            ..entry(item.clone(), State::Failed)
        }]
    });
    assert_eq!(failed.text, "Steward: Failed");
    assert_eq!(
        failed.notes,
        ["“Nightly” worked on it", "Its worktree is gone"]
    );
    assert!(failed.can_remove && failed.can_mark);
}

#[test]
fn only_work_that_a_bot_takes_can_be_marked() {
    let computer = Computer::new();
    let item = computer.item();
    let subject = ItemRef::of(&item);
    for entries in [vec![], vec![entry(subject, State::Failed)]] {
        for (taken, can_mark) in [
            (Taken::NOTHING, false),
            (Taken::Projects(vec![item.project.clone()]), true),
            (Taken::Everywhere, true),
        ] {
            let queue = Queue {
                entries: entries.clone(),
                taken,
            };
            assert_eq!(stewarding(&queue, &item, &[]).can_mark, can_mark);
        }
    }
}

#[test]
fn one_that_will_be_merged_says_so() {
    let merges = read(|item| {
        vec![Entry {
            mode: Mode::Merge,
            automation: None,
            ..entry(item.clone(), State::Queued)
        }]
    });
    assert_eq!(
        merges.text,
        "Steward and merge: Queued 1 · no automation on"
    );
    assert_eq!(merges.notes, [NOTHING_STARTS]);
}

#[test]
fn marking_leaves_the_merge_to_the_person() {
    let mark = |item| api::Call::StewardWork { item };
    let queued = |item: &ItemRef| {
        Ok(Some(Queue {
            entries: vec![entry(item.clone(), State::Queued)],
            ..Default::default()
        }))
    };
    let new: fn(&ItemRef) -> Vec<Entry> = |_| Vec::new();
    let done: fn(&ItemRef) -> Vec<Entry> = |item| vec![entry(item.clone(), State::Done)];
    for before in [new, done] {
        let (asked, said) = answer(mark, before, queued);
        let Some(steward::Request::Mark { items, mode }) = asked else {
            panic!("{asked:?}");
        };
        assert_eq!((items.len(), mode), (1, Mode::Soft));
        assert_eq!(said.unwrap().text, "Steward: Queued 1");
    }
}

#[test]
fn marking_what_is_in_the_queue_already_changes_nothing() {
    for state in [State::Queued, State::Running, State::NeedsMe] {
        let (asked, said) = answer(
            |item| api::Call::StewardWork { item },
            |item| {
                vec![Entry {
                    mode: Mode::Merge,
                    ..entry(item.clone(), state)
                }]
            },
            unchanged,
        );
        assert_eq!(asked, None);
        assert!(said.unwrap().text.starts_with("Steward and merge: "));
    }
}

#[test]
fn one_is_taken_off_by_its_own_entry() {
    let remove = |item| api::Call::UnstewardWork { item };
    let mut id = None;
    let (asked, said) = answer(
        remove,
        |item| {
            let own = entry(item.clone(), State::Queued);
            id = Some(own.id);
            vec![ahead(item), own]
        },
        |item| {
            Ok(Some(Queue {
                entries: vec![ahead(item)],
                ..Default::default()
            }))
        },
    );
    assert_eq!(
        asked,
        Some(steward::Request::Remove {
            ids: vec![id.unwrap()]
        })
    );
    assert_eq!(said.unwrap().state, None);

    let (asked, said) = answer(remove, |item| vec![ahead(item)], unchanged);
    assert_eq!(asked, None);
    assert!(said.unwrap().can_mark);
}

#[test]
fn a_change_whose_answer_was_lost_may_have_been_made() {
    let code = |after| {
        answer(
            |item| api::Call::StewardWork { item },
            |_| Vec::new(),
            |_| after,
        )
        .1
        .unwrap_err()
        .code
    };
    assert_eq!(
        code(Err(ControlError::ConnectionClosed)),
        api::ErrorCode::OutcomeUnknown
    );
    for refused in [
        Ok(None),
        Err(ControlError::NotSent(Box::new(
            ControlError::ConnectionClosed,
        ))),
    ] {
        assert_eq!(code(refused), api::ErrorCode::Unavailable);
    }
}

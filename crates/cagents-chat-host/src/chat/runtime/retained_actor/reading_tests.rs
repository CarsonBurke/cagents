use super::*;
use crate::chat::runtime::Update;
use crate::chat::runtime::retained_actor::transport::{ActorInspection, Attached};
use crate::chat::{ItemContent, NativeContinuity, RequestKind};
use serde_json::json;

/// What helpers of released versions answered, as they put it. Each file was
/// recorded from that release: a chat that waits for a plan's approval, and
/// one whose turn ended while no daemon ran. A version stays here for as long
/// as a chat may live, so never record one again to make a test pass.
const RELEASED: &[(&str, &str)] = &[("0.2.19", include_str!("released/0.2.19.json"))];

/// The answers of one chat of a release, by request.
fn answers(released: &str, chat: &str) -> std::collections::BTreeMap<String, Value> {
    let answers: Vec<(String, String, Result<Value, String>)> =
        serde_json::from_str(released).unwrap();
    answers
        .into_iter()
        .filter(|(named, _, _)| named == chat)
        .filter_map(|(_, method, answer)| Some((method, answer.ok()?)))
        .collect()
}

/// `T` as it is, leaving nothing out.
fn whole<T: DeserializeOwned>(version: &str, answer: &Value) -> T {
    serde_json::from_str(&answer.to_string())
        .unwrap_or_else(|error| panic!("a helper of {version} can no longer be read: {error}"))
}

fn waiting_snapshot() -> Value {
    answers(RELEASED[0].1, "asks")["snapshot"].clone()
}

#[test]
fn every_released_helper_is_read_whole() {
    for (version, released) in RELEASED {
        let waiting = answers(released, "asks");
        let finished = answers(released, "finishes");
        for answers in [&waiting, &finished] {
            for (method, state) in [("inspect", "state"), ("attach", "resident")] {
                let _: Resident = whole(version, &answers[method][state]);
            }
            let inspected: ActorInspection = whole(version, &answers["inspect"]);
            let _: Attached = whole(version, &answers["attach"]);
            let resident: Resident = whole(version, &answers["state"]);
            // It says nothing of what restricts its conversation, which is
            // not the same as saying that nothing does.
            assert_eq!(resident.delegation_restrictions, None);
            let snapshot: Snapshot = whole(version, &answers["snapshot"]);
            assert_eq!(inspected.source.id, inspected.identity.record.terminal);
            assert_eq!(resident.session_id, snapshot.session_id);
            assert!(!snapshot.items.is_empty());
        }
        let resident: Resident = whole(version, &waiting["state"]);
        assert!(resident.waiting);
        assert_eq!(resident.requests[0].kind, RequestKind::Plan);
        assert_eq!(resident.requests[0].actions.len(), 3);
        let outcomes: Vec<OutboxEntry> = whole(version, &finished["outbox_unacked"]);
        assert!(outcomes.iter().any(|entry| matches!(
            entry.update,
            Update::Execution {
                update: crate::agent_execution::Update::Finished {
                    state: crate::agent_execution::State::Succeeded,
                    ..
                },
                ..
            }
        )));
    }
}

#[test]
fn an_unknown_word_costs_only_the_part_that_says_it() {
    let mut told = waiting_snapshot();
    let known: Snapshot = serde_json::from_value(told.clone()).unwrap();
    let items = told["items"].as_array_mut().unwrap();
    let mut spoken = items[0].clone();
    spoken["role"] = json!("Narrator");
    let mut drawn = items[0].clone();
    drawn["content"] = json!({"Hologram": {"depth": 3}});
    items.insert(1, spoken);
    items.push(drawn);
    told["capabilities"]["skill_reach"] = json!("Everywhere");
    told["selected_model"] = json!({"family": "later"});
    told["arrived_later"] = json!([1, 2, 3]);

    let read: Snapshot = super::read(told).unwrap();
    assert_eq!(read.items, known.items);
    assert_eq!(read.requests, known.requests);
    assert_eq!(read.commands.len(), known.commands.len());
    assert_eq!(read.selected_model, None);
    assert_eq!(read.usage, known.usage);
    assert_eq!(
        read.capabilities.permission_modes,
        known.capabilities.permission_modes
    );
}

#[test]
fn every_message_of_a_long_conversation_is_read_for_itself() {
    let mut told = waiting_snapshot();
    let items = told["items"].as_array_mut().unwrap();
    let mut message = items[0].clone();
    assert!(message["content"]["Text"].is_object());
    // More parts than one entry may lose, but one in each message.
    message["at"] = json!("today");
    let count = MOST_LEFT_OUT * 2;
    *items = (0..count)
        .map(|index| {
            let mut message = message.clone();
            message["id"] = json!(format!("message-{index}"));
            message
        })
        .collect();
    let read: Snapshot = super::read(told).unwrap();
    assert_eq!(read.items.len(), count);
    assert!(
        read.items
            .iter()
            .all(|item| { item.at.is_none() && matches!(item.content, ItemContent::Text { .. }) })
    );
}

/// The follower isn't served a read twice, so one message that this version
/// cannot read must not cost it the others.
#[test]
fn an_unknown_message_costs_the_follower_only_that_one() {
    let message = waiting_snapshot()["items"][0].clone();
    let mut drawn = message.clone();
    drawn["content"] = json!({"Hologram": {"depth": 3}});
    let mut told = serde_json::to_value(Unread::default()).unwrap();
    told["items"] = json!([drawn, message]);
    told["more"] = json!(true);
    let read: Unread = super::read(told).unwrap();
    assert_eq!(read.items.len(), 1);
    assert_eq!(json!(read.items[0].id), message["id"]);
    assert!(read.more);
}

#[test]
fn a_request_is_shown_whole_or_not_at_all() {
    let known = waiting_snapshot()["requests"][0].clone();
    let requests = |request: Value| {
        let mut told = waiting_snapshot();
        told["requests"] = json!([request, known]);
        super::read::<Snapshot>(told).unwrap().requests
    };
    // Its description says what the subject does.
    let mut subject = known.clone();
    subject["subject"] = json!({"Teleport": {"to": "elsewhere"}});
    let shown = requests(subject);
    assert_eq!(shown.len(), 2);
    assert_eq!(shown[0], shown[1]);
    for (part, value) in [
        ("kind", json!("Bargain")),
        (
            "actions",
            json!([{"id": "approve", "label": {"en": "Approve"}}]),
        ),
        ("fields", json!([{"id": "consent"}])),
    ] {
        let mut request = known.clone();
        request[part] = value;
        assert_eq!(
            requests(request).len(),
            1,
            "{part} is part of what is asked"
        );
    }
}

#[test]
fn what_says_who_a_helper_is_is_never_left_out() {
    let state = answers(RELEASED[0].1, "asks")["state"].clone();
    for (part, value) in [
        ("provider_process", json!({"pid": "42"})),
        ("native_continuity", json!("Telepathic")),
        ("session_id", json!(42)),
        ("continuity_loss", json!("all of it")),
        ("outbox_latest", json!("many")),
    ] {
        let mut told = state.clone();
        told[part] = value;
        assert!(
            super::read::<Resident>(told).is_err(),
            "{part} was left out"
        );
    }
    let mut told = waiting_snapshot();
    told["native_continuity"] = json!("Telepathic");
    assert!(super::read::<Snapshot>(told).is_err());
    let mut close = state.clone();
    close["close"]["actor_id"] = json!(1);
    assert!(super::read::<Resident>(close).is_err());
}

#[test]
fn a_state_is_read_the_same_within_an_answer_and_alone() {
    let mut attached = answers(RELEASED[0].1, "asks")["attach"].clone();
    attached["resident"]["activity"] = json!("Dreaming");
    attached["resident"]["close"]["activity"] = json!("Dreaming");
    attached["resident"]["finished_at"] = json!("yesterday");
    let _: Attached = serde_json::from_value(attached.clone()).unwrap();
    let _: Attached = serde_json::from_str(&attached.to_string()).unwrap();
    let Reading(resident): Reading<Resident> =
        serde_json::from_str(&attached["resident"].to_string()).unwrap();
    assert_eq!(resident.finished_at, None);
    assert_eq!(resident.activity, ActivityState::Unknown);
    assert_eq!(resident.close.activity, ActivityState::Unknown);
    assert!(resident.busy);
    assert_eq!(
        resident.native_continuity,
        NativeContinuity::RetainedClaudeActor { protocol: 2 }
    );
    let absent: Option<Reading<Resident>> = serde_json::from_str("null").unwrap();
    assert!(absent.is_none());
}

#[test]
fn an_outcome_that_cannot_be_read_takes_its_turn() {
    let mut told = answers(RELEASED[0].1, "finishes")["outbox_unacked"].clone();
    let known: Vec<OutboxEntry> = serde_json::from_value(told.clone()).unwrap();
    let outcomes = told.as_array_mut().unwrap();
    let last = known.last().unwrap().sequence;
    // A result counted otherwise, then an outcome of another kind, then one
    // this version knows.
    outcomes[known.len() - 1]["update"]["Execution"]["update"]["Finished"]["result"]["usage"] =
        json!({"moons": 2});
    outcomes.push(json!({"sequence": last + 1, "update": {"Foretold": {"on": "Friday"}}}));
    let mut next = outcomes[0].clone();
    next["sequence"] = json!(last + 2);
    outcomes.push(next);
    let read: Vec<OutboxEntry> = super::read(told.clone()).unwrap();
    assert_eq!(
        read.iter().map(|entry| entry.sequence).collect::<Vec<_>>(),
        known
            .iter()
            .map(|entry| entry.sequence)
            .chain([last + 1, last + 2])
            .collect::<Vec<_>>()
    );
    assert!(matches!(
        &read[known.len() - 1].update,
        Update::Execution {
            update: crate::agent_execution::Update::Finished {
                state: crate::agent_execution::State::Succeeded,
                result,
            },
            ..
        } if !result.text.is_empty() && result.usage == Usage::default()
    ));
    assert_eq!(read[known.len()].update, Update::Presentation);
    assert_eq!(read[known.len() + 1].update, known[0].update);
    // Without its place, nothing could be acknowledged.
    told[0]["sequence"] = json!("first");
    assert!(super::read::<Vec<OutboxEntry>>(told).is_err());
}

#[test]
fn a_restriction_that_cannot_be_read_still_restricts() {
    use crate::agent_execution::permission::Restriction;

    let mut state = answers(RELEASED[0].1, "asks")["state"].clone();
    let mut read = |restrictions: Value| {
        state["delegation_restrictions"] = restrictions;
        whole::<Resident>("a later version", &state).delegation_restrictions
    };
    assert_eq!(read(json!([])), Some(Vec::new()));
    assert_eq!(
        read(json!(["Sandbox", "PermissionRules"])),
        Some(vec![Restriction::Sandbox, Restriction::PermissionRules])
    );
    assert_eq!(
        read(json!(["Sandbox", {"OnlyReads": "/project"}])),
        Some(vec![Restriction::Sandbox, Restriction::UnreadableSettings])
    );
    for unknown in [json!({"mode": "Sandbox"}), Value::Null] {
        assert_eq!(read(unknown), Some(vec![Restriction::UnreadableSettings]));
    }
}

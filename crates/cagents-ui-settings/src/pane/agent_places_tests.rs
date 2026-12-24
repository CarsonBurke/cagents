//! What the Agents at once settings say and offer.

use cagents::{
    agent::Provider,
    agent_execution::{
        Lineage, State,
        concurrency::{Caller, Holder, Limits, Place, Places},
    },
    model::{AgentId, RunId, TerminalId},
};

use super::{
    agent_places::{self, AgentPlaces},
    new_chats_tests::{Read, read_group, says},
};

fn place(title: &str, state: State, caller: Caller) -> Place {
    Place {
        holder: Holder {
            agent: AgentId::new(),
            run: RunId::new(),
            state,
        },
        provider: Provider::Claude,
        session: Some(TerminalId::new()),
        title: Some(title.into()),
        caller,
        out_of_usage: false,
    }
}

fn read(shown: &AgentPlaces<'_>, width: f32) -> Read {
    read_group(agent_places::group(shown), "", width).unwrap()
}

#[test]
fn the_places_say_who_holds_them_and_only_an_interrupted_one_offers_to_close() {
    let chat = Caller::Session {
        lineage: Lineage(TerminalId::new()),
        title: Some("Fix the sidebar".into()),
    };
    let places = Places {
        limits: Limits {
            per_caller: 8,
            total: 32,
        },
        problem: None,
        holders: vec![
            place("Look at the logs", State::Running, chat.clone()),
            place("Mine", State::Waiting, Caller::Person),
            place("Cut short", State::Interrupted, chat),
        ],
    };
    let shown = AgentPlaces {
        places: Some(&places),
        ..Default::default()
    };
    for width in [320.0, 900.0] {
        let read = read(&shown, width);
        assert!(says(&read, "3 of 32 places in use."));
        assert!(says(&read, "Started by “Fix the sidebar”"));
        assert!(says(&read, "2 of 8"));
        assert!(says(&read, "Started by you"));
        assert!(says(&read, "Close Cut short"));
        assert!(!says(&read, "Close Mine"));
    }
}

#[test]
fn a_full_house_says_no_other_can_start_and_the_rest_wait_behind_a_button() {
    let places = Places {
        limits: Limits {
            per_caller: 8,
            total: 10,
        },
        problem: None,
        holders: (0..10)
            .map(|index| place(&format!("Agent {index}."), State::Running, Caller::Person))
            .collect(),
    };
    let mut shown = AgentPlaces {
        places: Some(&places),
        ..Default::default()
    };
    let few = read(&shown, 900.0);
    assert!(says(&few, "10 of 10 places in use, so no other can start."));
    assert!(says(&few, "Show all 10"));
    assert!(!says(&few, "Agent 9."));
    shown.all = true;
    assert!(says(&read(&shown, 900.0), "Agent 9."));
}

#[test]
fn a_single_agent_is_not_hidden_behind_a_button() {
    let mut last = place("Agent 8.", State::Accepted, Caller::Person);
    last.out_of_usage = true;
    let places = Places {
        limits: Limits {
            per_caller: 8,
            total: 32,
        },
        problem: None,
        holders: (0..8)
            .map(|index| place(&format!("Agent {index}."), State::Accepted, Caller::Person))
            .chain([last])
            .collect(),
    };
    let read = read(
        &AgentPlaces {
            places: Some(&places),
            ..Default::default()
        },
        900.0,
    );
    assert!(says(&read, "Starting"));
    assert!(says(&read, "Agent 8."));
    assert!(says(&read, "Out of usage"));
    assert!(!says(&read, "Show all"));
    assert!(!says(&read, "Show fewer"));
}

#[test]
fn a_failed_read_and_a_failed_close_say_so_beside_what_is_listed() {
    let places = Places {
        limits: Limits {
            per_caller: 8,
            total: 32,
        },
        problem: None,
        holders: vec![place("Cut short", State::Interrupted, Caller::Person)],
    };
    let read = read(
        &AgentPlaces {
            places: Some(&places),
            unread: Some("Couldn't view agents."),
            unclosed: Some((places.holders[0].holder.agent, "It is working again.")),
            ..Default::default()
        },
        900.0,
    );
    assert!(says(
        &read,
        "This may be out of date. Couldn't view agents."
    ));
    assert!(says(&read, "Try again"));
    assert!(says(&read, "It is working again."));
    assert!(says(&read, "Close Cut short"));
}

#[test]
fn places_that_were_never_read_say_so() {
    let shown = AgentPlaces {
        unread: Some("Couldn't view agents."),
        ..Default::default()
    };
    let read = read(&shown, 900.0);
    assert!(says(&read, "Couldn't view agents."));
    assert!(says(&read, "Try again"));
}

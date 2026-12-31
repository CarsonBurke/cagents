//! What a trigger for new candidates reads of a real repository's board.

use super::{
    holders::tests::{Daemon, list},
    *,
};
use crate::{
    candidates::{AuthorIdentity, Candidate, State},
    host::{
        automations::new_candidates::read,
        model::automation_candidates::{Card, Place},
    },
};

const ADDRESS: &str = "https://github.com/owner/repo/pull/7";

fn cards(daemon: &Daemon, filed: &[(Candidate, Option<AuthorIdentity>)]) -> Option<Vec<Card>> {
    let board = daemon.work.all_as_it_stands(&daemon.host).unwrap();
    read(&board, filed).remove(&daemon.repository())
}

fn login(cards: Vec<Card>) -> Card {
    let mut cards = cards.into_iter();
    cards.find(|card| card.key == "branch:fix/login").unwrap()
}

fn polled(daemon: &Daemon, forge: Forge) {
    let mut shared = daemon.work.shared();
    shared.projects.get_mut(&daemon.repository()).unwrap().forge = forge;
}

fn synced(error: Option<&str>) -> Forge {
    Forge::Synced {
        at_unix_ms: now_unix_ms(),
        error: error.map(Into::into),
    }
}

#[test]
fn a_project_says_nothing_until_all_of_it_is_read() {
    let daemon = Daemon::new();
    for unread in [
        Forge::Pending,
        Forge::Unavailable {
            reason: "Not signed in".into(),
        },
        synced(Some("Timed out")),
    ] {
        polled(&daemon, unread);
        assert!(cards(&daemon, &[]).is_none());
    }
    polled(&daemon, synced(None));
    let cards = cards(&daemon, &[]).unwrap();
    let main = cards.iter().find(|card| card.key == "branch:main");
    assert!(main.is_none_or(|main| main.place == Place::Unlisted));
    let card = login(cards);
    assert_eq!(card.place, Place::Listed);
    assert_eq!(card.pull_request.as_deref(), Some(ADDRESS));
    assert_eq!(card.candidate.pull_request.as_deref(), Some(ADDRESS));
    assert_eq!(card.candidate.title, "Pull request 7");
    assert_eq!(card.candidate.branch.as_deref(), Some("fix/login"));
    assert_eq!(card.candidate.worktree, Some(daemon.login()));
    assert_eq!(card.candidate.project, daemon.repository());
    assert_eq!(card.candidate.filed_by, None);
}

#[test]
fn a_run_is_told_who_filed_it() {
    let daemon = Daemon::new();
    polled(&daemon, synced(None));
    let filed = |state| Candidate {
        id: uuid::Uuid::new_v4(),
        title: "Fix the login".into(),
        description: String::new(),
        project: daemon.repository(),
        worktree: daemon.login(),
        branch: "fix/login".into(),
        base_branch: "main".into(),
        author: None,
        created_ms: 1,
        updated_ms: 1,
        state,
        channel: None,
        last_viewed_ms: None,
        worktree_gone: false,
        session_ended: false,
    };
    let author = AuthorIdentity {
        title: Some("Login agent".into()),
        provider: None,
    };
    let told = |filed| login(cards(&daemon, &[(filed, Some(author.clone()))]).unwrap());
    let card = told(filed(State::Open));
    assert_eq!(card.candidate.filed_by.as_deref(), Some("Login agent"));
    // Its pull request speaks for it.
    assert_eq!(card.candidate.title, "Pull request 7");
    assert_eq!(told(filed(State::Discarded)).candidate.filed_by, None);

    list(&daemon.work, &daemon.repository(), Vec::new());
    let card = told(filed(State::Open));
    assert_eq!(card.pull_request, None);
    assert_eq!(card.candidate.title, "Fix the login");
}

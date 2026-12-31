use super::*;

const ATLAS: &str = "/atlas/.git";
const BORG: &str = "/borg/.git";
const PULL: &str = "https://github.com/me/atlas/pull/7";

fn card(branch: &str, began_ms: u64) -> Card {
    Card {
        key: format!("branch:{branch}"),
        pull_request: None,
        began_ms: Some(began_ms),
        place: Place::Listed,
        sessions: Vec::new(),
        candidate: NewCandidate {
            project: ATLAS.into(),
            title: branch.into(),
            branch: Some(branch.into()),
            worktree: None,
            pull_request: None,
            filed_by: None,
        },
    }
}

fn placed(branch: &str, place: Place) -> Card {
    Card {
        place,
        ..card(branch, 0)
    }
}

/// A trigger turned on at 100 that saw `cards` in one project first.
fn watching(cards: &[Card]) -> Watch {
    let mut watch = Watch::new(100);
    watch.cover(&[ATLAS.into()], 150);
    look(&mut watch, cards);
    watch
}

fn look(watch: &mut Watch, cards: &[Card]) {
    watch.look(ATLAS.as_ref(), cards, &BTreeSet::new(), 200);
}

fn new(watch: &Watch, project: &str, cards: &[Card]) -> Vec<String> {
    let waiting = watch.waiting(project.as_ref(), cards);
    let titles = waiting
        .iter()
        .map(|(_, _, card)| card.candidate.title.clone());
    titles.collect()
}

#[test]
fn only_what_enters_the_list_later_is_new() {
    // One began after the trigger was turned on, before the first look.
    let mut cards = vec![card("old", 50), card("fresh", 120)];
    cards.push(Card {
        began_ms: None,
        ..card("undated", 0)
    });
    cards.push(placed("draft", Place::Unlisted));
    let mut watch = watching(&cards);
    assert_eq!(new(&watch, ATLAS, &cards), ["fresh"]);

    // An old branch enters it once there is work on it.
    cards[3].place = Place::Listed;
    // The old one only changed, and left it for a while.
    cards[0].pull_request = Some(PULL.into());
    cards[0].place = Place::Unlisted;
    look(&mut watch, &cards);
    assert_eq!(new(&watch, ATLAS, &cards), ["fresh", "draft"]);
    cards[0].place = Place::Listed;
    look(&mut watch, &cards);
    assert_eq!(new(&watch, ATLAS, &cards), ["fresh", "draft"]);
}

#[test]
fn what_a_project_that_opens_later_brings_along_is_not_new() {
    let mut watch = watching(&[]);
    watch.cover(&[ATLAS.into(), BORG.into()], 500);
    let cards = [card("theirs", 400), card("since", 600)];
    watch.look(BORG.as_ref(), &cards, &BTreeSet::new(), 700);
    assert_eq!(new(&watch, BORG, &cards), ["since"]);
    // Closed, it is forgotten.
    watch.cover(&[ATLAS.into()], 800);
    assert!(new(&watch, BORG, &cards).is_empty());
}

#[test]
fn a_pull_request_is_known_by_whatever_branch_and_project_it_shows_in() {
    let with_pull = |branch| Card {
        pull_request: Some(PULL.into()),
        ..card(branch, 0)
    };
    let mut watch = watching(&[with_pull("fix/login")]);
    let renamed = [with_pull("fix/sign-in")];
    look(&mut watch, &renamed);
    assert!(new(&watch, ATLAS, &renamed).is_empty());

    watch.cover(&[ATLAS.into(), BORG.into()], 150);
    watch.look(BORG.as_ref(), &[], &BTreeSet::new(), 200);
    watch.look(BORG.as_ref(), &renamed, &BTreeSet::new(), 300);
    assert!(new(&watch, BORG, &renamed).is_empty());
}

#[test]
fn more_work_under_the_name_of_what_merged_is_new() {
    let mut watch = watching(&[card("fix", 50)]);
    look(&mut watch, &[placed("fix", Place::Over)]);
    let again = [card("fix", 50)];
    look(&mut watch, &again);
    assert_eq!(new(&watch, ATLAS, &again), ["fix"]);
}

#[test]
fn what_cannot_be_read_is_told_once_it_can() {
    // Old work that can't be read yet doesn't seem new later.
    let mut watch = watching(&[placed("old", Place::Unread)]);
    let mut cards = [card("old", 50), placed("fresh", Place::Unread)];
    look(&mut watch, &cards);
    assert!(new(&watch, ATLAS, &cards).is_empty());
    cards[1].place = Place::Listed;
    look(&mut watch, &cards);
    assert_eq!(new(&watch, ATLAS, &cards), ["fresh"]);
}

#[test]
fn the_work_of_its_own_runs_never_starts_it() {
    let mut watch = watching(&[]);
    let session = TerminalId::new();
    let cards = [Card {
        sessions: vec![TerminalId::new(), session],
        ..card("made-by-the-bot", 120)
    }];
    watch.look(ATLAS.as_ref(), &cards, &[session].into(), 200);
    // Nor once the session left it.
    let left = [card("made-by-the-bot", 120)];
    look(&mut watch, &left);
    assert!(new(&watch, ATLAS, &left).is_empty());
}

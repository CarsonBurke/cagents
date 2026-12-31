use super::*;
use crate::automations::{PromptScope, Schedule, SchedulePattern};

const PROJECT: &str = "/atlas/.git";
const HOUR: u64 = 60 * 60 * 1000;
/// A time at which an hour begins.
const NOON: u64 = 500_000 * HOUR;

fn watcher(schedule: Option<Schedule>) -> Watcher {
    let mut watcher = Watcher {
        id: Uuid::new_v4(),
        name: "Triage".into(),
        execution_revision: 1,
        trigger: 1,
        repository: PROJECT.into(),
        scope: PromptScope::Project,
        schedule,
        busy: false,
        watch: Default::default(),
    };
    watcher.watch.cover(&[PROJECT.into()], 0);
    watcher
        .watch
        .look(PROJECT.as_ref(), &[], &BTreeSet::new(), 0);
    watcher
}

fn hourly() -> Option<Schedule> {
    Some(Schedule {
        pattern: SchedulePattern::Hourly { minute: 0 },
        timezone: "UTC".into(),
    })
}

fn board(count: usize) -> BTreeMap<PathBuf, Vec<Card>> {
    let card = |number| Card {
        key: format!("branch:{number:03}"),
        pull_request: None,
        began_ms: None,
        place: Place::Listed,
        sessions: Vec::new(),
        candidate: NewCandidate {
            project: PROJECT.into(),
            title: format!("{number:03}"),
            branch: None,
            worktree: None,
            pull_request: None,
            filed_by: None,
        },
    };
    [(PROJECT.into(), (0..count).map(card).collect())].into()
}

fn decide(
    watcher: &mut Watcher,
    boards: &BTreeMap<PathBuf, Vec<Card>>,
    busy: bool,
    now_ms: u64,
) -> Decision {
    if let Some(cards) = boards.get(Path::new(PROJECT)) {
        watcher
            .watch
            .look(PROJECT.as_ref(), cards, &BTreeSet::new(), now_ms);
    }
    consider(watcher, &[PROJECT.into()], boards, busy, now_ms).unwrap()
}

#[test]
fn they_start_a_run_as_they_appear_or_once_the_one_before_is_over() {
    let mut watcher = watcher(None);
    let nothing = decide(&mut watcher, &board(0), false, 1);
    assert!(nothing.start.is_none() && nothing.again.is_none());
    let waits = decide(&mut watcher, &board(2), true, 2);
    assert!(waits.start.is_none() && waits.again.is_some());
    let (told, given) = decide(&mut watcher, &board(2), false, 3).start.unwrap();
    assert_eq!(told.len(), 2);
    assert_eq!(given.cards.len(), 2);
    assert_eq!(given.next, None);
}

#[test]
fn one_run_is_told_of_only_so_many() {
    let mut watcher = watcher(None);
    let (told, given) = decide(&mut watcher, &board(MAX_AT_ONCE + 5), false, 1)
        .start
        .unwrap();
    assert_eq!(told.len(), MAX_AT_ONCE);
    assert_eq!(told[0].title, "000");
    assert_eq!(given.cards.len(), MAX_AT_ONCE);
}

#[test]
fn on_a_schedule_they_wait_for_its_time_and_nothing_new_passes_it_by() {
    let mut watcher = watcher(hourly());
    let start = decide(&mut watcher, &board(0), false, NOON + 1);
    assert!(start.start.is_none() && start.again.is_some());
    let due = |watcher: &Watcher| watcher.watch.next.as_ref().unwrap().due_ms;
    assert_eq!(due(&watcher), NOON + HOUR);

    assert!(
        decide(&mut watcher, &board(0), false, NOON + HOUR)
            .start
            .is_none()
    );
    assert_eq!(due(&watcher), NOON + 2 * HOUR);

    let early = decide(&mut watcher, &board(1), false, NOON + HOUR + 5);
    assert!(early.start.is_none(), "it isn't time");
    let (told, given) = decide(&mut watcher, &board(1), false, NOON + 2 * HOUR + 5)
        .start
        .unwrap();
    assert_eq!(told.len(), 1);
    // The claim of the run keeps this, or its time stays due.
    assert_eq!(given.next.unwrap().due_ms, NOON + 3 * HOUR);
    assert_eq!(due(&watcher), NOON + 2 * HOUR);
}

#[test]
fn a_time_that_comes_before_the_board_is_read_is_kept_for_a_while() {
    let mut watcher = watcher(hourly());
    decide(&mut watcher, &board(0), false, NOON + 1);
    let unread = BTreeMap::new();
    let waits = decide(&mut watcher, &unread, false, NOON + HOUR);
    assert!(waits.start.is_none());
    assert_eq!(waits.again, Some(RETRY));
    let read = decide(&mut watcher, &board(1), false, NOON + HOUR + 60_000);
    assert!(read.start.is_some());
    // One missed for longer passes.
    let late = decide(&mut watcher, &unread, false, NOON + HOUR + HOUR / 2);
    assert!(late.start.is_none());
    assert_eq!(watcher.watch.next.as_ref().unwrap().due_ms, NOON + 2 * HOUR);
}

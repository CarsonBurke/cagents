use super::super::tests::adapter;
use super::super::*;

/// A thread in full access, in an account without a permission profile.
fn full_access() -> Codex {
    let mut codex = adapter();
    codex
        .confirmed_policy
        .config_read(&json!({"config":{}}), false);
    report(&mut codex, "never", "dangerFullAccess");
    codex.confirmed_policy.attached(&json!({
        "approvalPolicy":"never","sandbox":{"type":"dangerFullAccess"},
        "activePermissionProfile":null}));
    assert_eq!(shown(&codex), Some("yolo"));
    codex
}

/// As [`full_access`], with a goal that begins turns by itself.
fn with_goal() -> Codex {
    let mut codex = full_access();
    goal(&mut codex, "active");
    codex
}

fn shown(codex: &Codex) -> Option<&str> {
    codex.permission_mode.as_deref()
}

fn report(codex: &mut Codex, approval: &str, sandbox: &str) -> Step {
    codex
        .receive(
            json!({"method":"thread/settings/updated","params":{"threadId":"thread-exact",
            "threadSettings":{"approvalPolicy":approval,"sandboxPolicy":{"type":sandbox},
                "activePermissionProfile":null}}}),
        )
        .unwrap()
}

/// Codex reports the mode [`read_only`] asks for.
fn updated(codex: &mut Codex) -> Step {
    report(codex, "on-request", "readOnly")
}

fn choose(codex: &mut Codex, mode: &str) -> Result<Step, String> {
    codex.command(Command::SetPermissionMode { mode: mode.into() })
}

/// Asks for a narrower mode. Gives the request, which goes out once a goal
/// under way is paused.
fn read_only(codex: &mut Codex) -> Value {
    let mut step = choose(codex, "readOnly").unwrap();
    if step.writes[0]["method"] == "thread/goal/set" {
        step = goal_paused(codex, &step);
    }
    assert_eq!(sent(&step), ["thread/settings/update"]);
    step.writes.remove(0)
}

/// Codex pauses the goal as `step` asks, before it reports that.
fn goal_paused(codex: &mut Codex, step: &Step) -> Step {
    assert_eq!(sent(step), ["thread/goal/set"]);
    assert_eq!(step.writes[0]["params"]["status"], "paused");
    assert_eq!(step.writes[0]["params"]["origin"], "automatic");
    codex
        .receive(json!({"id":step.writes[0]["id"],"result":{"goal":goal_of("paused")}}))
        .unwrap()
}

fn goal_of(status: &str) -> Value {
    json!({"threadId":"thread-exact","objective":"Fix the build","status":status,"createdAt":7})
}

fn goal(codex: &mut Codex, status: &str) -> Step {
    codex
        .receive(
            json!({"method":"thread/goal/updated","params":{"threadId":"thread-exact",
            "turnId":null,"goal":goal_of(status)}}),
        )
        .unwrap()
}

/// The status each request in `step` gives the goal.
fn goal_asked(step: &Step) -> Vec<&str> {
    step.writes
        .iter()
        .filter(|frame| frame["method"] == "thread/goal/set")
        .filter_map(|frame| frame["params"]["status"].as_str())
        .collect()
}

fn rows(step: &Step) -> Vec<&str> {
    step.events
        .iter()
        .filter_map(|event| match event {
            Event::Item(Item {
                role: Role::System,
                content: ItemContent::Text { text, .. },
                ..
            }) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn refuse(codex: &mut Codex, request: &Value) -> Step {
    codex
        .receive(json!({"id":request["id"],"error":{"code":-32600,"message":"no"}}))
        .unwrap()
}

fn answer(codex: &mut Codex, request: &Value) -> Step {
    codex
        .receive(json!({"id":request["id"],"result":{}}))
        .unwrap()
}

fn turn(codex: &mut Codex, id: &str, boundary: &str, status: &str) -> Step {
    codex
        .receive(json!({"method":boundary,"params":{
            "threadId":"thread-exact","turn":{"id":id,"status":status,"items":[]}}}))
        .unwrap()
}

fn begins(codex: &mut Codex, id: &str) -> Step {
    turn(codex, id, "turn/started", "inProgress")
}

fn ends(codex: &mut Codex, id: &str) -> Step {
    turn(codex, id, "turn/completed", "completed")
}

/// As [`ends`], for a turn that ran on after Codex had the mode.
fn ends_well_after(codex: &mut Codex, id: &str) -> Step {
    let from = &mut codex
        .settling
        .as_mut()
        .expect("a mode settles")
        .runs_on_from;
    *from = Some(from.expect("Codex has the mode") - std::time::Duration::from_millis(500));
    ends(codex, id)
}

fn prompt(codex: &mut Codex) -> Result<Step, String> {
    codex.command(Command::Prompt {
        text: "Go on".into(),
        attachments: Vec::new(),
        mode: PromptMode::Send,
    })
}

fn sends_turn(step: &Step) -> bool {
    step.writes
        .iter()
        .any(|frame| frame["method"] == "turn/start")
}

/// Nothing began for as long as that has to last.
fn quiet(codex: &mut Codex) -> Step {
    let at = codex.outcome_deadline().expect("it waits only so long");
    assert!(
        codex
            .expire_outcome(at - std::time::Duration::from_millis(1))
            .is_none()
    );
    let step = codex.expire_outcome(at).expect("nothing began");
    assert!(codex.expire_outcome(at).is_none(), "it is done once");
    step
}

#[test]
fn a_chat_where_nothing_begins_by_itself_shows_the_mode_at_once() {
    let mut codex = full_access();
    let asked = read_only(&mut codex);
    answer(&mut codex, &asked);
    let there = updated(&mut codex);
    assert!(
        there
            .events
            .contains(&Event::PermissionMode(Some("readOnly".into())))
    );
    assert!(
        !there
            .events
            .iter()
            .any(|event| matches!(event, Event::NextPermissionMode(_)))
    );
    assert!(!codex.mode_pending());
    assert!(codex.outcome_deadline().is_none());

    // A message sent behind the change waits for Codex's answer alone, and
    // begins in it, whichever is told first.
    let mut codex = full_access();
    let asked = read_only(&mut codex);
    assert!(!sends_turn(&prompt(&mut codex).unwrap()));
    assert!(sends_turn(&answer(&mut codex, &asked)));
    begins(&mut codex, "ours");
    updated(&mut codex);
    assert_eq!(shown(&codex), Some("readOnly"));
    assert!(!codex.mode_pending());
}

/// Nothing allows more than full access, so no earlier turn can.
#[test]
fn full_access_is_in_force_at_once_where_no_mode_was_shown() {
    let mut codex = adapter();
    report(&mut codex, "never", "dangerFullAccess");
    assert_eq!(shown(&codex), Some("yolo"));
    begins(&mut codex, "running");
    assert_eq!(shown(&codex), Some("yolo"));
    assert!(!codex.mode_pending());
    let steered = says(&mut codex, "Look here", PromptMode::Steer).unwrap();
    assert_eq!(sent(&steered), ["turn/steer"]);
}

/// Codex: the update's answer, the turn's start, the report, the turn's end.
#[test]
fn a_turn_that_began_before_the_report_keeps_the_mode_it_has() {
    let mut codex = full_access();
    let asked = read_only(&mut codex);
    answer(&mut codex, &asked);
    let begun = begins(&mut codex, "earlier");
    assert!(
        begun
            .events
            .contains(&Event::NextPermissionMode(Some("readOnly".into()))),
        "it is told as the next turn's"
    );
    updated(&mut codex);
    assert_eq!(codex.next_mode_told.as_deref(), Some("readOnly"));
    assert_eq!(shown(&codex), Some("yolo"));
    assert!(codex.mode_pending());
    assert!(codex.outcome_deadline().is_none(), "its end can be far off");

    let ended = ends(&mut codex, "earlier");
    let mode = ended
        .events
        .iter()
        .position(|event| *event == Event::PermissionMode(Some("readOnly".into())))
        .expect("the mode is in force");
    let rests = ended
        .events
        .iter()
        .position(|event| matches!(event, Event::Status { busy: false, .. }))
        .unwrap();
    assert!(mode < rests, "a chat at rest shows the mode it has");
    assert!(ended.events.contains(&Event::NextPermissionMode(None)));
    assert!(!codex.mode_pending());
}

/// Codex: the update's answer, the report, the start of the goal's turn.
#[test]
fn a_goals_turn_that_begins_after_the_report_has_the_mode_before() {
    let mut codex = with_goal();
    let asked = read_only(&mut codex);
    answer(&mut codex, &asked);
    updated(&mut codex);
    assert_eq!(shown(&codex), Some("yolo"));
    begins(&mut codex, "late");
    assert_eq!(shown(&codex), Some("yolo"));
    assert!(codex.outcome_deadline().is_none());
    ends(&mut codex, "late");
    assert_eq!(shown(&codex), Some("yolo"));
    assert!(codex.mode_pending());
    quiet(&mut codex);
    assert_eq!(shown(&codex), Some("readOnly"));
    assert!(!codex.mode_pending());
}

/// Codex may have ended a turn and begun the next before it took the mode, and
/// tell of the end only after that.
#[test]
fn a_turn_that_ends_just_after_the_report_says_nothing_of_the_next() {
    let mut codex = with_goal();
    begins(&mut codex, "earlier");
    codex.settle_asked("readOnly");
    codex.settle_answered();
    updated(&mut codex);
    ends(&mut codex, "earlier");
    begins(&mut codex, "next");
    assert_eq!(shown(&codex), Some("yolo"));
    assert!(codex.mode_pending());
    ends(&mut codex, "next");
    assert_eq!(shown(&codex), Some("yolo"));
    quiet(&mut codex);
    assert_eq!(shown(&codex), Some("readOnly"));
}

#[test]
fn a_turn_that_ends_well_after_the_report_is_followed_by_one_in_the_mode() {
    let mut codex = with_goal();
    begins(&mut codex, "earlier");
    codex.settle_asked("readOnly");
    codex.settle_answered();
    updated(&mut codex);
    ends_well_after(&mut codex, "earlier");
    assert_eq!(shown(&codex), Some("yolo"));
    begins(&mut codex, "next");
    assert_eq!(shown(&codex), Some("readOnly"));
    assert!(!codex.mode_pending());

    // It runs on only from when Codex has said both.
    let mut codex = with_goal();
    begins(&mut codex, "earlier");
    codex.settle_asked("readOnly");
    updated(&mut codex);
    assert!(codex.settling.as_ref().unwrap().runs_on_from.is_none());
    codex.settle_answered();
    assert!(codex.settling.as_ref().unwrap().runs_on_from.is_some());
}

/// Codex: the update's answer, a whole turn, and only then the report.
#[test]
fn a_turn_that_ended_before_the_report_says_nothing_of_the_next() {
    let mut codex = with_goal();
    let asked = read_only(&mut codex);
    answer(&mut codex, &asked);
    begins(&mut codex, "first");
    ends(&mut codex, "first");
    updated(&mut codex);
    begins(&mut codex, "second");
    assert_eq!(shown(&codex), Some("yolo"));
    ends(&mut codex, "second");
    quiet(&mut codex);
    assert_eq!(shown(&codex), Some("readOnly"));
}

#[test]
fn a_turn_that_begins_later_still_takes_the_mode_back() {
    let mut codex = full_access();
    codex.queue_stale = true;
    let asked = read_only(&mut codex);
    answer(&mut codex, &asked);
    updated(&mut codex);
    quiet(&mut codex);
    assert_eq!(shown(&codex), Some("readOnly"));
    let back = begins(&mut codex, "late");
    assert_eq!(shown(&codex), Some("yolo"));
    assert!(codex.mode_pending());
    let told = |wanted: Event| back.events.iter().position(|event| *event == wanted);
    let next = told(Event::NextPermissionMode(Some("readOnly".into())));
    let earlier = told(Event::PermissionMode(Some("yolo".into())));
    assert!(next.expect("it still counts from the next") < earlier.expect("taken back"));
    ends_well_after(&mut codex, "late");
    quiet(&mut codex);
    assert_eq!(shown(&codex), Some("readOnly"));
    begins(&mut codex, "next");
    assert_eq!(shown(&codex), Some("readOnly"));
}

#[test]
fn a_message_waits_until_no_goals_turn_could_take_it_in() {
    let mut codex = with_goal();
    let asked = read_only(&mut codex);
    assert!(!sends_turn(&prompt(&mut codex).unwrap()));
    assert!(!sends_turn(&answer(&mut codex, &asked)));
    assert!(!sends_turn(&updated(&mut codex)));
    assert!(!sends_turn(&begins(&mut codex, "late")));
    assert!(codex.outcome_deadline().is_none());
    assert!(!sends_turn(&ends(&mut codex, "late")));
    assert!(sends_turn(&quiet(&mut codex)));
    assert_eq!(shown(&codex), Some("readOnly"));
    begins(&mut codex, "ours");
    assert_eq!(shown(&codex), Some("readOnly"));
}

/// The turn that is stopped never had it.
#[test]
fn a_message_that_waited_while_another_turn_was_stopped_is_not_called_unread() {
    let mut codex = with_goal();
    let asked = read_only(&mut codex);
    assert!(!sends_turn(&prompt(&mut codex).unwrap()));
    answer(&mut codex, &asked);
    updated(&mut codex);
    begins(&mut codex, "late");
    let stopped = turn(&mut codex, "late", "turn/completed", "interrupted");
    assert!(
        rows(&stopped)
            .iter()
            .all(|row| !row.contains("read this message"))
    );
    let goes = quiet(&mut codex);
    let start = goes
        .writes
        .iter()
        .find(|frame| frame["method"] == "turn/start")
        .expect("the message goes out");
    let began = codex
        .receive(json!({"id":start["id"],
            "result":{"turn":{"id":"ours","status":"inProgress","items":[]}}}))
        .unwrap();
    assert!(
        rows(&began)
            .iter()
            .all(|row| !row.contains("read this message"))
    );
    // Its own turn can still be stopped before Codex reads it.
    begins(&mut codex, "ours");
    let stopped = turn(&mut codex, "ours", "turn/completed", "interrupted");
    assert!(
        rows(&stopped)
            .iter()
            .any(|row| row.contains("read this message"))
    );
}

/// Until the thread's mode is confirmed, the chat can show one that Codex never
/// reported. The thread may be in one that allows more.
#[test]
fn a_mode_that_only_shows_does_not_make_the_same_one_count_at_once() {
    let mut codex = full_access();
    codex.unconfirmed = Some("Codex has this chat open with other permissions than it had.".into());
    codex.permission_mode = Some("workspaceWrite".into());
    let step = choose(&mut codex, "workspaceWrite").unwrap();
    assert_eq!(sent(&step), ["thread/settings/update"]);
    begins(&mut codex, "earlier");
    answer(&mut codex, &step.writes[0]);
    assert!(!codex.mode_in_force(), "a turn runs in the mode before");
    assert!(codex.unconfirmed.is_some());
}

#[test]
fn a_wider_mode_counts_at_once() {
    let mut codex = with_goal();
    let asked = read_only(&mut codex);
    answer(&mut codex, &asked);
    updated(&mut codex);
    quiet(&mut codex);
    let wider = codex
        .command(Command::SetPermissionMode {
            mode: "workspaceWrite".into(),
        })
        .unwrap();
    answer(&mut codex, &wider.writes[0]);
    report(&mut codex, "on-request", "workspaceWrite");
    assert_eq!(shown(&codex), Some("workspaceWrite"));
    assert!(codex.outcome_deadline().is_none());

    // The one before, chosen again while the narrower one waits.
    let mut codex = full_access();
    let asked = read_only(&mut codex);
    answer(&mut codex, &asked);
    begins(&mut codex, "earlier");
    updated(&mut codex);
    report(&mut codex, "never", "dangerFullAccess");
    assert!(!codex.mode_pending());
    ends(&mut codex, "earlier");
    assert_eq!(shown(&codex), Some("yolo"));
}

#[test]
fn a_process_that_ends_leaves_the_mode_it_took() {
    let mut codex = full_access();
    let asked = read_only(&mut codex);
    answer(&mut codex, &asked);
    begins(&mut codex, "earlier");
    updated(&mut codex);
    assert_eq!(shown(&codex), Some("yolo"));
    assert_eq!(
        codex.unanswered_permission_mode().as_deref(),
        Some("readOnly")
    );
    assert!(
        codex
            .settle_mode_at_exit()
            .contains(&Event::PermissionMode(Some("readOnly".into())))
    );
    assert!(codex.settle_mode_at_exit().is_empty());
    assert_eq!(codex.unanswered_permission_mode(), None);
}

#[test]
fn a_process_that_ends_tells_the_mode_chosen_last_that_it_never_showed() {
    // Its goal's pause goes first, so Codex wasn't asked for the mode.
    let mut codex = with_goal();
    let step = choose(&mut codex, "readOnly").unwrap();
    assert_eq!(sent(&step), ["thread/goal/set"]);
    assert_eq!(
        codex.unanswered_permission_mode().as_deref(),
        Some("readOnly")
    );

    // A wider one chosen while the narrower one it reported waits for a turn.
    let mut codex = full_access();
    let asked = read_only(&mut codex);
    answer(&mut codex, &asked);
    begins(&mut codex, "earlier");
    updated(&mut codex);
    codex.settle_mode_at_exit();
    codex.mode_unreported = Some(("workspaceWrite".into(), std::time::Instant::now()));
    assert_eq!(shown(&codex), Some("readOnly"));
    assert_eq!(
        codex.unanswered_permission_mode().as_deref(),
        Some("workspaceWrite")
    );
}

fn says(codex: &mut Codex, text: &str, mode: PromptMode) -> Result<Step, String> {
    codex.command(Command::Prompt {
        text: text.into(),
        attachments: Vec::new(),
        mode,
    })
}

fn sent(step: &Step) -> Vec<&str> {
    step.writes
        .iter()
        .filter_map(|frame| frame["method"].as_str())
        .collect()
}

#[test]
fn a_turn_in_the_mode_before_takes_no_message_and_leaves_the_rest_usable() {
    let mut codex = with_goal();
    codex.queue_available = true;
    let asked = read_only(&mut codex);
    answer(&mut codex, &asked);
    updated(&mut codex);
    begins(&mut codex, "late");

    let steered = says(&mut codex, "Look here", PromptMode::Steer).err();
    assert!(
        steered
            .unwrap()
            .contains("began before your permission change")
    );
    assert!(!codex.courier_steers());
    for text in ["First", "Second"] {
        let queued = says(&mut codex, text, PromptMode::Queue).unwrap();
        assert!(queued.writes.is_empty());
        assert!(queued.prompt_queued);
    }
    let paused = says(&mut codex, "/goal pause", PromptMode::Steer).unwrap();
    assert_eq!(paused.writes[0]["params"]["status"], "paused");

    // A turn that was there when the mode was chosen takes messages as before.
    let mut codex = full_access();
    begins(&mut codex, "earlier");
    codex.settle_asked("readOnly");
    codex.settle_answered();
    updated(&mut codex);
    let steered = says(&mut codex, "Look here", PromptMode::Steer).unwrap();
    assert_eq!(sent(&steered), ["turn/steer"]);
}

#[test]
fn a_message_queued_before_the_answer_waits_locally_for_the_mode() {
    let mut codex = with_goal();
    codex.queue_available = true;
    let asked = read_only(&mut codex);
    begins(&mut codex, "late");
    let queued = says(&mut codex, "Next", PromptMode::Queue).unwrap();
    assert!(queued.writes.is_empty());
    assert!(queued.prompt_queued);
    assert!(sent(&answer(&mut codex, &asked)).is_empty());
    assert!(!codex.queued_turn_pending());
}

/// Nothing begins turns by itself here, and Codex can still refuse the mode.
/// Gives the request for that.
fn queued_before_the_answer() -> (Codex, Value) {
    let mut codex = full_access();
    codex.queue_available = true;
    begins(&mut codex, "running");
    let asked = read_only(&mut codex);
    // The turn that runs still takes what is meant for it.
    let steered = says(&mut codex, "Look here", PromptMode::Steer).unwrap();
    assert_eq!(sent(&steered), ["turn/steer"]);
    let queued = says(&mut codex, "Next", PromptMode::Queue).unwrap();
    assert!(queued.writes.is_empty());
    assert!(queued.prompt_queued);
    (codex, asked)
}

/// The locally queued message is held for the reader and never starts in yolo.
fn stays_held(codex: &mut Codex, step: &Step) {
    assert!(!sends_turn(step));
    assert!(codex.capabilities().queue_holds);
    assert_eq!(shown(codex), Some("yolo"));
    assert!(!sends_turn(&ends(codex, "running")));
    assert!(!codex.queued_turn_pending());
}

#[test]
fn a_message_queued_during_a_turn_starts_once_codex_takes_the_mode() {
    let (mut codex, asked) = queued_before_the_answer();
    assert!(sent(&answer(&mut codex, &asked)).is_empty());
    updated(&mut codex);
    ends(&mut codex, "running");
    assert_eq!(shown(&codex), Some("readOnly"));
    assert!(codex.queued_turn_pending());
    let started = codex.prepare_queued_turn().unwrap();
    assert_eq!(sent(&started), ["turn/start"]);
}

#[test]
fn a_message_queued_during_a_turn_stays_held_where_codex_refuses_the_mode() {
    let (mut codex, asked) = queued_before_the_answer();
    let refused = refuse(&mut codex, &asked);
    stays_held(&mut codex, &refused);
}

#[test]
fn a_message_queued_during_a_turn_stays_held_where_codex_does_not_answer() {
    let (mut codex, asked) = queued_before_the_answer();
    let at = codex.outcome_deadline().expect("it waits only so long");
    let given_up = codex.expire_outcome(at).expect("it is given up");
    stays_held(&mut codex, &given_up);
    // An answer after all doesn't auto-send a reader-held message.
    let late = answer(&mut codex, &asked);
    assert!(!sends_turn(&late));
    assert!(!codex.queued_turn_pending());
}

#[test]
fn a_pause_goes_out_past_a_message_that_waits_for_the_mode() {
    let mut codex = with_goal();
    read_only(&mut codex);
    assert!(prompt(&mut codex).unwrap().writes.is_empty());
    assert!(prompt(&mut codex).is_err());
    let paused = codex
        .command(Command::Slash {
            command: "/goal pause".into(),
        })
        .unwrap();
    assert_eq!(paused.writes[0]["params"]["status"], "paused");
}

/// The change itself is over once the late turn runs.
#[test]
fn a_message_written_just_after_a_late_turn_waits_for_another() {
    let mut codex = with_goal();
    let asked = read_only(&mut codex);
    answer(&mut codex, &asked);
    updated(&mut codex);
    begins(&mut codex, "late");
    ends(&mut codex, "late");
    assert!(codex.switch.is_none());
    assert!(!sends_turn(&prompt(&mut codex).unwrap()));
    assert!(!sends_turn(&begins(&mut codex, "later")));
    assert!(!sends_turn(&ends(&mut codex, "later")));
    assert!(sends_turn(&quiet(&mut codex)));
    assert_eq!(shown(&codex), Some("readOnly"));
}

#[test]
fn a_queue_that_is_being_read_can_begin_a_turn_too() {
    let stale: fn(&mut Codex) = |codex| codex.queue_stale = true;
    let read: fn(&mut Codex) = |codex| {
        codex.pending.insert(
            "queue".into(),
            Pending::QueueList(std::time::Instant::now()),
        );
    };
    for unread in [stale, read] {
        let mut codex = full_access();
        unread(&mut codex);
        let asked = read_only(&mut codex);
        answer(&mut codex, &asked);
        updated(&mut codex);
        assert_eq!(shown(&codex), Some("yolo"));
        quiet(&mut codex);
        assert_eq!(shown(&codex), Some("readOnly"));
    }
}

/// Only the answer to the last choice counts, and only where it holds for more
/// than the moment.
#[test]
fn a_refused_mode_is_told_unless_codex_could_take_it_later() {
    let told = |step: &Step| {
        step.events
            .iter()
            .any(|event| *event == Event::PermissionModeRefused("readOnly".into()))
    };
    let mut codex = full_access();
    let asked = read_only(&mut codex);
    assert!(told(&refuse(&mut codex, &asked)));

    for code in [-32001, -32603] {
        let mut codex = full_access();
        let asked = read_only(&mut codex);
        let refused = codex
            .receive(json!({"id":asked["id"],"error":{"code":code,"message":"no"}}))
            .unwrap();
        assert!(!told(&refused), "{code}");
    }

    let mut codex = full_access();
    begins(&mut codex, "under way");
    let asked = read_only(&mut codex);
    assert!(!told(&refuse(&mut codex, &asked)));

    let mut codex = full_access();
    let first = read_only(&mut codex);
    codex
        .command(Command::SetPermissionMode {
            mode: "workspaceWrite".into(),
        })
        .unwrap();
    assert!(!told(&refuse(&mut codex, &first)));
}

#[test]
fn an_earlier_choice_that_is_refused_says_nothing_of_the_last() {
    let mut codex = full_access();
    let first = read_only(&mut codex);
    // It goes out once the first has its answer.
    let chosen = choose(&mut codex, "workspaceWrite").unwrap();
    assert!(chosen.writes.is_empty());
    let last = refuse(&mut codex, &first).writes.remove(0);
    begins(&mut codex, "earlier");
    answer(&mut codex, &last);
    report(&mut codex, "on-request", "workspaceWrite");
    assert_eq!(shown(&codex), Some("yolo"));
    ends(&mut codex, "earlier");
    assert_eq!(shown(&codex), Some("workspaceWrite"));
}

#[test]
fn a_mode_reported_but_never_answered_counts_after_a_while() {
    let mut codex = with_goal();
    let asked = read_only(&mut codex);
    updated(&mut codex);
    let mut steps = Vec::new();
    for _ in 0..2 {
        assert_eq!(shown(&codex), Some("yolo"));
        let at = codex.outcome_deadline().expect("it waits only so long");
        steps.push(codex.expire_outcome(at).expect("it goes on"));
    }
    assert_eq!(shown(&codex), Some("readOnly"));
    assert!(codex.outcome_deadline().is_none());
    // An answer that comes after all changes nothing.
    steps.push(answer(&mut codex, &asked));
    assert_eq!(shown(&codex), Some("readOnly"));
    assert!(
        !steps
            .iter()
            .flat_map(|step| &step.events)
            .any(|event| matches!(event, Event::Error { .. }))
    );
}

#[test]
fn a_goal_rests_until_the_mode_is_in_force() {
    let mut codex = with_goal();
    let pause = choose(&mut codex, "readOnly").unwrap();
    let paused = goal_paused(&mut codex, &pause);
    assert_eq!(
        rows(&paused),
        ["The goal goes on once this chat has its permission mode."]
    );
    assert!(rows(&goal(&mut codex, "paused")).is_empty());
    let answered = answer(&mut codex, &paused.writes[0]);
    let reported = updated(&mut codex);
    assert!(goal_asked(&answered).is_empty() && goal_asked(&reported).is_empty());
    assert_eq!(shown(&codex), Some("yolo"));
    let there = quiet(&mut codex);
    assert_eq!(shown(&codex), Some("readOnly"));
    assert_eq!(goal_asked(&there), ["active"]);
    assert!(rows(&goal(&mut codex, "active")).is_empty());
    begins(&mut codex, "goal");
    assert_eq!(shown(&codex), Some("readOnly"));
}

/// Codex can tell of a turn it had begun for the goal after it answered the
/// pause, after it answered for the mode, and after it reported that.
#[test]
fn a_goals_turn_that_shows_late_is_waited_for() {
    for before in 0..3 {
        let mut codex = with_goal();
        let asked = read_only(&mut codex);
        assert!(!sends_turn(&prompt(&mut codex).unwrap()));
        let mut steps = Vec::new();
        if before == 0 {
            steps.push(begins(&mut codex, "late"));
        }
        steps.push(answer(&mut codex, &asked));
        if before == 1 {
            steps.push(begins(&mut codex, "late"));
        }
        steps.push(updated(&mut codex));
        if before == 2 {
            steps.push(begins(&mut codex, "late"));
        }
        assert_eq!(shown(&codex), Some("yolo"), "{before}");
        assert_eq!(codex.next_mode_told.as_deref(), Some("readOnly"));
        assert!(codex.outcome_deadline().is_none(), "{before}");
        steps.push(ends(&mut codex, "late"));
        assert_eq!(shown(&codex), Some("yolo"), "{before}");
        assert!(!steps.iter().any(sends_turn), "{before}");
        assert!(steps.iter().all(|step| goal_asked(step).is_empty()));
        let there = quiet(&mut codex);
        assert_eq!(shown(&codex), Some("readOnly"), "{before}");
        assert!(sends_turn(&there), "{before}");
        assert_eq!(goal_asked(&there), ["active"], "{before}");
    }
}

#[test]
fn a_narrower_mode_can_be_chosen_while_a_turn_runs() {
    let mut codex = full_access();
    begins(&mut codex, "running");
    let step = choose(&mut codex, "readOnly").unwrap();
    assert_eq!(sent(&step), ["thread/settings/update"]);
    assert!(
        step.events
            .contains(&Event::NextPermissionMode(Some("readOnly".into())))
    );
    answer(&mut codex, &step.writes[0]);
    assert_eq!(codex.next_mode_told.as_deref(), Some("readOnly"));
    updated(&mut codex);
    assert_eq!(shown(&codex), Some("yolo"));
    // The mode the turn has, chosen again, takes that back.
    let back = choose(&mut codex, "yolo").unwrap();
    assert_eq!(sent(&back), ["thread/settings/update"]);
    assert_eq!(codex.next_mode_told.as_deref(), Some("readOnly"));
    answer(&mut codex, &back.writes[0]);
    let kept = report(&mut codex, "never", "dangerFullAccess");
    assert!(kept.events.contains(&Event::NextPermissionMode(None)));
    ends(&mut codex, "running");
    assert_eq!(shown(&codex), Some("yolo"));

    // One that allows more isn't taken before the turn ends.
    let mut codex = full_access();
    let asked = read_only(&mut codex);
    answer(&mut codex, &asked);
    updated(&mut codex);
    assert!(sends_turn(&prompt(&mut codex).unwrap()));
    begins(&mut codex, "running");
    assert!(choose(&mut codex, "workspaceWrite").is_err());
    assert_eq!(shown(&codex), Some("readOnly"));

    // The goal's turn goes on, and the goal rests after it.
    let mut codex = with_goal();
    begins(&mut codex, "goal");
    let asked = read_only(&mut codex);
    answer(&mut codex, &asked);
    updated(&mut codex);
    ends(&mut codex, "goal");
    assert_eq!(shown(&codex), Some("yolo"));
    assert_eq!(goal_asked(&quiet(&mut codex)), ["active"]);
    assert_eq!(shown(&codex), Some("readOnly"));
}

#[test]
fn a_stop_leaves_a_goal_paused_that_rests_for_the_mode() {
    let mut codex = with_goal();
    begins(&mut codex, "goal");
    let asked = read_only(&mut codex);
    let stopped = codex.interrupt_by_reader().unwrap();
    assert_eq!(sent(&stopped), ["turn/interrupt"]);
    assert_eq!(
        rows(&stopped),
        ["Goal paused. Send /goal resume to carry on."]
    );
    answer(&mut codex, &asked);
    updated(&mut codex);
    turn(&mut codex, "goal", "turn/completed", "interrupted");
    assert!(goal_asked(&quiet(&mut codex)).is_empty());
    assert_eq!(shown(&codex), Some("readOnly"));
}

/// "Deny and stop the turn" is a stop too.
#[test]
fn a_stop_chosen_on_an_approval_leaves_a_goal_paused_that_rests_for_the_mode() {
    let mut codex = with_goal();
    begins(&mut codex, "goal");
    let asked = read_only(&mut codex);
    codex
        .receive(
            json!({"id":7,"method":"item/commandExecution/requestApproval",
            "params":{"threadId":"thread-exact","turnId":"goal","itemId":"tool",
                "command":"cargo fetch"}}),
        )
        .unwrap();
    let request_id = codex.requests.keys().next().unwrap().clone();
    let stopped = codex
        .command(Command::Answer {
            request_id,
            action: "cancel".into(),
            answers: Vec::new(),
        })
        .unwrap();
    assert_eq!(
        stopped.writes,
        [json!({"id":7,"result":{"decision":"cancel"}})]
    );
    assert_eq!(
        rows(&stopped),
        ["Goal paused. Send /goal resume to carry on."]
    );
    answer(&mut codex, &asked);
    updated(&mut codex);
    turn(&mut codex, "goal", "turn/completed", "interrupted");
    assert!(goal_asked(&quiet(&mut codex)).is_empty());
    assert_eq!(shown(&codex), Some("readOnly"));
}

#[test]
fn a_goal_command_decides_over_a_goal_that_rests_for_the_mode() {
    let command = |codex: &mut Codex, text: &str| {
        codex
            .command(Command::Slash {
                command: text.into(),
            })
            .unwrap()
    };
    let mut codex = with_goal();
    let asked = read_only(&mut codex);
    goal(&mut codex, "paused");
    let paused = command(&mut codex, "/goal pause");
    let told = codex
        .receive(json!({"id":paused.writes[0]["id"],"result":{"goal":goal_of("paused")}}))
        .unwrap();
    assert_eq!(rows(&told), ["Goal paused: Fix the build"]);
    answer(&mut codex, &asked);
    updated(&mut codex);
    assert!(goal_asked(&quiet(&mut codex)).is_empty());

    // Asking for it changes nothing.
    let mut codex = with_goal();
    let asked = read_only(&mut codex);
    let get = command(&mut codex, "/goal");
    let told = codex
        .receive(json!({"id":get.writes[0]["id"],"result":{"goal":goal_of("paused")}}))
        .unwrap();
    assert_eq!(
        rows(&told),
        ["Goal paused: Fix the build. The goal goes on once this chat has its permission mode."]
    );
    answer(&mut codex, &asked);
    updated(&mut codex);
    assert_eq!(goal_asked(&quiet(&mut codex)), ["active"]);
}

#[test]
fn a_goal_set_going_elsewhere_while_it_rests_is_left_alone() {
    let mut codex = with_goal();
    let asked = read_only(&mut codex);
    goal(&mut codex, "paused");
    goal(&mut codex, "active");
    answer(&mut codex, &asked);
    updated(&mut codex);
    assert_eq!(shown(&codex), Some("yolo"));
    assert!(goal_asked(&quiet(&mut codex)).is_empty());
    assert_eq!(shown(&codex), Some("readOnly"));
}

#[test]
fn a_goal_codex_does_not_pause_goes_on_and_the_mode_still_follows() {
    const GOES_ON: &str =
        "Codex didn't pause the goal while its permission mode changes, so the goal keeps working.";
    for answered in [true, false] {
        let mut codex = with_goal();
        let pause = choose(&mut codex, "readOnly").unwrap();
        let step = if answered {
            refuse(&mut codex, &pause.writes[0])
        } else {
            let at = codex.outcome_deadline().expect("it waits only so long");
            codex.expire_outcome(at).unwrap()
        };
        assert_eq!(rows(&step), [GOES_ON]);
        assert_eq!(sent(&step), ["thread/settings/update"]);
        answer(&mut codex, &step.writes[0]);
        updated(&mut codex);
        assert_eq!(shown(&codex), Some("yolo"));
        assert!(goal_asked(&quiet(&mut codex)).is_empty());
        assert_eq!(shown(&codex), Some("readOnly"));
    }
}

const MODE_REFUSED: &str = "Codex didn't take the new permission mode, so the goal is paused. Send /goal resume to go on with it in the mode this chat has.";

/// The person was told that the goal keeps working.
#[test]
fn a_goal_that_codex_pauses_too_late_is_set_going_again() {
    let given_up = || {
        let mut codex = with_goal();
        let pause = choose(&mut codex, "readOnly").unwrap();
        let at = codex.outcome_deadline().unwrap();
        let mode = codex.expire_outcome(at).unwrap().writes.remove(0);
        (codex, pause.writes[0]["id"].clone(), mode)
    };
    // Whichever comes first, its answer or its report.
    for answer_first in [true, false] {
        let (mut codex, pause, mode) = given_up();
        answer(&mut codex, &mode);
        updated(&mut codex);
        quiet(&mut codex);
        assert_eq!(shown(&codex), Some("readOnly"));
        let answered = json!({"id":pause,"result":{"goal":goal_of("paused")}});
        let first = if answer_first {
            codex.receive(answered.clone()).unwrap()
        } else {
            goal(&mut codex, "paused")
        };
        assert_eq!(goal_asked(&first), ["active"], "{answer_first}");
        assert!(rows(&first).is_empty(), "{answer_first}");
        let second = if answer_first {
            goal(&mut codex, "paused")
        } else {
            codex.receive(answered).unwrap()
        };
        assert!(goal_asked(&second).is_empty(), "{answer_first}");
        assert!(rows(&second).is_empty(), "{answer_first}");
        assert!(rows(&goal(&mut codex, "active")).is_empty());
    }

    // It ended by itself since, or so long ago that this is another's pause.
    for ended in [
        Some("complete"),
        Some("blocked"),
        Some("usageLimited"),
        None,
    ] {
        let (mut codex, pause, mode) = given_up();
        answer(&mut codex, &mode);
        updated(&mut codex);
        quiet(&mut codex);
        if let Some(status) = ended {
            goal(&mut codex, status);
        } else {
            let (_, since) = codex.goals.late_pause.as_mut().expect("it is awaited");
            *since -= std::time::Duration::from_secs(60);
        }
        let late = codex
            .receive(json!({"id":pause,"result":{"goal":goal_of("paused")}}))
            .unwrap();
        assert!(goal_asked(&late).is_empty(), "{ended:?}");
        assert!(
            goal_asked(&goal(&mut codex, "paused")).is_empty(),
            "{ended:?}"
        );
    }

    // Before the mode is there, it rests for that as if it had come in time.
    let (mut codex, pause, mode) = given_up();
    let late = codex
        .receive(json!({"id":pause,"result":{"goal":goal_of("paused")}}))
        .unwrap();
    assert!(goal_asked(&late).is_empty());
    assert_eq!(
        rows(&late),
        ["The goal goes on once this chat has its permission mode."]
    );
    answer(&mut codex, &mode);
    updated(&mut codex);
    assert_eq!(goal_asked(&quiet(&mut codex)), ["active"]);

    // Codex refused the mode since.
    let (mut codex, pause, mode) = given_up();
    refuse(&mut codex, &mode);
    let late = codex
        .receive(json!({"id":pause,"result":{"goal":goal_of("paused")}}))
        .unwrap();
    assert!(goal_asked(&late).is_empty());
    assert_eq!(rows(&late), [MODE_REFUSED]);

    // The person paused it since.
    let (mut codex, pause, mode) = given_up();
    answer(&mut codex, &mode);
    updated(&mut codex);
    quiet(&mut codex);
    codex.interrupt_by_reader().unwrap();
    let late = codex
        .receive(json!({"id":pause,"result":{"goal":goal_of("paused")}}))
        .unwrap();
    assert!(goal_asked(&late).is_empty());
    assert!(goal_asked(&goal(&mut codex, "paused")).is_empty());
}

#[test]
fn a_turn_that_began_before_the_choice_was_sent_takes_no_message() {
    let mut codex = with_goal();
    let pause = choose(&mut codex, "readOnly").unwrap();
    begins(&mut codex, "late");
    assert!(codex.turn_missed_the_mode());
    let asked = goal_paused(&mut codex, &pause).writes.remove(0);
    assert_eq!(asked["method"], "thread/settings/update");
    assert!(codex.turn_missed_the_mode());
    let steered = says(&mut codex, "Look here", PromptMode::Steer).err();
    assert!(
        steered
            .unwrap()
            .contains("began before your permission change")
    );
    answer(&mut codex, &asked);
    updated(&mut codex);
    assert!(codex.turn_missed_the_mode());

    // One that ran as the mode was chosen takes messages.
    let mut codex = with_goal();
    begins(&mut codex, "earlier");
    let asked = read_only(&mut codex);
    answer(&mut codex, &asked);
    updated(&mut codex);
    assert!(!codex.turn_missed_the_mode());
}

#[test]
fn a_goal_stays_paused_where_codex_refuses_the_mode() {
    let mut codex = with_goal();
    let asked = read_only(&mut codex);
    goal(&mut codex, "paused");
    let refused = refuse(&mut codex, &asked);
    assert_eq!(rows(&refused), [MODE_REFUSED]);
    assert!(goal_asked(&refused).is_empty());
    assert_eq!(shown(&codex), Some("yolo"));
    assert!(!codex.mode_pending());
}

/// A message, a goal's turn that Codex begins first, and only then the one
/// Codex named for the message.
fn named_behind_a_goals_turn() -> Codex {
    let mut codex = with_goal();
    let mut sent = prompt(&mut codex).unwrap();
    assert!(sends_turn(&sent));
    begins(&mut codex, "goal");
    codex
        .receive(json!({"id":sent.writes.remove(0)["id"],"result":{
            "turn":{"id":"message","status":"inProgress","items":[]}}}))
        .unwrap();
    let asked = read_only(&mut codex);
    answer(&mut codex, &asked);
    updated(&mut codex);
    ends(&mut codex, "goal");
    assert_eq!(shown(&codex), Some("yolo"));
    assert!(codex.quiet_deadline().unwrap() > std::time::Instant::now() + MODE_REPORT_WAIT / 2);
    codex
}

#[test]
fn a_messages_own_turn_that_starts_late_has_the_mode_before() {
    let mut codex = named_behind_a_goals_turn();
    begins(&mut codex, "message");
    assert_eq!(shown(&codex), Some("yolo"));
    assert!(codex.turn_missed_the_mode());
    assert!(codex.outcome_deadline().is_none());
    ends(&mut codex, "message");
    assert_eq!(shown(&codex), Some("yolo"));
    quiet(&mut codex);
    assert_eq!(shown(&codex), Some("readOnly"));

    // It never starts, and nothing waits for it for good.
    let mut codex = named_behind_a_goals_turn();
    assert!(!sends_turn(&prompt(&mut codex).unwrap()));
    let at = codex.outcome_deadline().unwrap();
    assert!(!sends_turn(&codex.expire_outcome(at).unwrap()));
    assert_eq!(shown(&codex), Some("yolo"));
    assert!(sends_turn(&quiet(&mut codex)));
    assert_eq!(shown(&codex), Some("readOnly"));
}

#[test]
fn a_later_choice_keeps_its_own_answer() {
    let mut codex = full_access();
    begins(&mut codex, "running");
    let first = read_only(&mut codex);
    updated(&mut codex);
    let chosen = choose(&mut codex, "workspaceWrite").unwrap();
    assert!(chosen.writes.is_empty(), "the first has no answer yet");
    assert_eq!(
        codex.next_mode_told.as_deref(),
        Some("readOnly"),
        "nothing says yet that Codex takes one that allows more than this"
    );
    codex.queue_stale = true;
    ends(&mut codex, "running");
    assert_eq!(shown(&codex), Some("yolo"));
    // The answer to the first asks for the last, which then has its own to
    // wait for.
    let last = answer(&mut codex, &first);
    assert_eq!(sent(&last), ["thread/settings/update"]);
    assert!(codex.quiet_deadline().is_none());
    assert_eq!(shown(&codex), Some("yolo"));
    let refused = refuse(&mut codex, &last.writes[0]);
    assert!(
        refused
            .events
            .iter()
            .any(|event| matches!(event, Event::Error { .. }))
    );
    let shows = codex.quiet_deadline().expect("the first one stands");
    codex.expire_outcome(shows).unwrap();
    assert_eq!(shown(&codex), Some("readOnly"));
}

#[test]
fn a_thread_joined_during_a_turn_tells_the_mode_it_is_owed_as_the_next() {
    let joined = |approval: &str, sandbox: &str, owed: bool| {
        let mut codex = adapter();
        if owed {
            codex.await_permission_mode("readOnly");
        }
        codex
            .call(
                &mut Step::default(),
                "thread/resume",
                json!({}),
                Pending::Attach {
                    renamed: None,
                    source_order: 0,
                },
            )
            .unwrap();
        let id = format!("cagents-{}", codex.next_id);
        codex
            .receive(
                json!({"id":id,"result":{"model":"model","approvalPolicy":approval,
                "sandbox":{"type":sandbox},"thread":{"id":"thread-exact",
                    "status":{"type":"active","activeFlags":[]},"canAcceptDirectInput":true}}}),
            )
            .unwrap();
        codex
    };
    let mut codex = joined("on-request", "readOnly", true);
    assert_eq!(shown(&codex), None);
    assert_eq!(codex.next_mode_told.as_deref(), Some("readOnly"));
    codex
        .receive(
            json!({"method":"thread/status/changed","params":{"threadId":"thread-exact",
            "status":{"type":"idle"}}}),
        )
        .unwrap();
    if let Some(at) = codex.quiet_deadline() {
        codex.expire_outcome(at).unwrap();
    }
    assert_eq!(shown(&codex), Some("readOnly"));
    assert_eq!(codex.next_mode_told, None);

    // Nothing allows more than this, and nobody chose another here.
    let codex = joined("never", "dangerFullAccess", true);
    assert_eq!(shown(&codex), Some("yolo"));
    let codex = joined("on-request", "readOnly", false);
    assert_eq!(shown(&codex), Some("readOnly"));
}

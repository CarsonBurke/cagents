use super::super::tests::adapter;
use super::*;
use crate::chat::StopCause;
use crate::chat::protocol::session_core::StopAttribution;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

const SET: &str = "Goal set. Codex will keep working on it.";
const PAUSED: &str = "Goal paused. Send /goal resume to carry on.";

/// The offline peer, which starts a goal's turns by itself as Codex does. A
/// turn holds at its pause until the peer is told to finish it.
const PEER: &str = r#"
import json, runpy, sys, tempfile, threading
from pathlib import Path
peer = runpy.run_path(sys.argv[1])
home = tempfile.TemporaryDirectory(prefix="codex-goals-")
for marker in sys.argv[2:]:
    (Path(home.name) / marker).touch()
scenario, lock, held = peer["Scenario"](), threading.Lock(), None
scenario.thread = "thread-exact"
def play(frames, generations):
    global held
    pause = next((index for index, frame in enumerate(frames) if "_sleep" in frame), None)
    sent = []
    scenario.play(frames[:pause], sent.append, lock, generations)
    if pause is not None:
        held = (frames[pause + 1:], generations)
    return sent
for line in sys.stdin:
    sent = []
    for request in json.loads(line):
        if request == "finish":
            sent += play(*held)
        else:
            frames = scenario.request(request, home.name)
            sent += play(frames, scenario.playback(frames))
        while frames := scenario.carry_on(home.name):
            sent += play(frames, scenario.playback(frames))
    print(json.dumps(sent), flush=True)
"#;

/// A Codex chat as it is shown, over the offline peer.
struct Chat {
    codex: Codex,
    snapshot: chat::Snapshot,
    peer: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    /// Every request the peer was sent.
    asked: Vec<Value>,
    /// What the composer was last told.
    answer: Option<Result<(), String>>,
}

impl Chat {
    fn with(markers: &[&str]) -> Self {
        let mut peer = std::process::Command::new("/usr/bin/python3")
            .args(["-I", "-c", PEER])
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../tests/fixtures/codex-tool-rows.py"),
            )
            // Its turns run no subagent.
            .arg("fixture-web-rows")
            .args(markers)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            codex: adapter(),
            snapshot: chat::Snapshot::default(),
            input: peer.stdin.take(),
            output: BufReader::new(peer.stdout.take().unwrap()),
            peer,
            asked: Vec::new(),
            answer: None,
        }
    }

    fn new() -> Self {
        Self::with(&["fixture-goals"])
    }

    fn peer(&mut self, requests: Vec<Value>) -> Vec<Value> {
        writeln!(self.input.as_mut().unwrap(), "{}", Value::from(requests)).unwrap();
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn take(&mut self, step: Step) {
        let mut steps = VecDeque::from([step]);
        while let Some(step) = steps.pop_front() {
            crate::chat::runtime::project_events_for_test(&mut self.snapshot, step.events);
            if let Some(PromptAcknowledgement::Settled { result, .. }) = step.prompt_acknowledgement
            {
                self.answer = Some(result);
            }
            if !step.writes.is_empty() {
                self.asked.extend(step.writes.iter().cloned());
                for frame in self.peer(step.writes) {
                    steps.push_back(self.codex.receive(frame).unwrap());
                }
            }
        }
    }

    fn types(&mut self, command: &str) -> Option<Result<(), String>> {
        self.answer = None;
        let step = self
            .codex
            .command(Command::Slash {
                command: command.into(),
            })
            .unwrap();
        self.take(step);
        self.answer.take()
    }

    fn finish_turn(&mut self) {
        for frame in self.peer(vec!["finish".into()]) {
            let step = self.codex.receive(frame).unwrap();
            self.take(step);
        }
    }

    fn asked(&self, method: &str) -> Vec<&Value> {
        self.asked
            .iter()
            .filter(|frame| frame["method"] == method)
            .map(|frame| &frame["params"])
            .collect()
    }

    fn rows(&self) -> Vec<(Role, &str)> {
        rows(&self.snapshot)
    }
}

impl Drop for Chat {
    fn drop(&mut self) {
        drop(self.input.take());
        let _ = self.peer.wait();
    }
}

/// What the chat says of its goal.
fn rows(snapshot: &chat::Snapshot) -> Vec<(Role, &str)> {
    snapshot
        .items
        .iter()
        .filter_map(|item| match &item.content {
            ItemContent::Text { text, .. } if text.to_lowercase().contains("goal") => {
                Some((item.role, text.as_str()))
            }
            _ => None,
        })
        .collect()
}

fn shown(codex: &mut Codex, snapshot: &mut chat::Snapshot, frame: Value) -> Step {
    let mut step = codex.receive(frame).unwrap();
    crate::chat::runtime::project_events_for_test(snapshot, std::mem::take(&mut step.events));
    step
}

fn updated(objective: &str, status: &str) -> Value {
    json!({"method":"thread/goal/updated","params":{"threadId":"thread-exact","turnId":null,
        "goal":goal_of(objective, status)}})
}

fn goal_of(objective: &str, status: &str) -> Value {
    json!({"threadId":"thread-exact","objective":objective,"status":status,"tokenBudget":null,
        "tokensUsed":0,"timeUsedSeconds":0,"createdAt":7,"updatedAt":8})
}

fn turn(method: &str, id: &str, status: &str) -> Value {
    json!({"method":method,"params":{"threadId":"thread-exact",
        "turn":{"id":id,"status":status,"items":[]}}})
}

/// The turn's first item, which no message began.
fn works(turn: &str) -> Value {
    json!({"method":"item/started","params":{"threadId":"thread-exact","turnId":turn,"startedAtMs":1,
        "item":{"type":"reasoning","id":"thought","summary":[],"content":[]}}})
}

fn slash(codex: &mut Codex, command: &str) -> Result<Step, String> {
    codex.command(Command::Slash {
        command: command.into(),
    })
}

fn methods(step: &Step) -> Vec<&str> {
    step.writes
        .iter()
        .filter_map(|write| write["method"].as_str())
        .collect()
}

fn attached(codex: &mut Codex, direct_input: bool) -> Vec<Event> {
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
        .receive(json!({"id":id,"result":{"model":"model","thread":{
            "id":"thread-exact","status":{"type":"idle"},"canAcceptDirectInput":direct_input}}}))
        .unwrap()
        .events
}

#[test]
fn a_goal_is_listed_only_where_the_thread_takes_input() {
    for direct_input in [true, false] {
        let commands = attached(&mut adapter(), direct_input)
            .into_iter()
            .find_map(|event| match event {
                Event::Commands(commands) => Some(commands),
                _ => None,
            })
            .unwrap();
        let names: Vec<_> = commands
            .iter()
            .map(|command| command.name.as_str())
            .collect();
        assert_eq!(names, if direct_input { vec!["goal"] } else { vec![] });
    }
}

#[test]
fn a_typed_goal_is_set_on_the_thread_and_never_sent_to_the_model() {
    let mut chat = Chat::new();
    assert_eq!(chat.types("/goal Fix the build"), Some(Ok(())));
    let set = chat.asked("thread/goal/set");
    assert_eq!(
        set,
        [
            &json!({"threadId":"thread-exact","objective":"Fix the build","status":"active",
            "tokenBudget":null,"origin":"user"})
        ]
    );
    assert!(chat.asked("turn/start").is_empty());
    let begun = [(Role::User, "/goal Fix the build"), (Role::System, SET)];
    assert_eq!(chat.rows(), begun);
    assert!(chat.snapshot.busy, "Codex began the goal's turn by itself");

    // It goes on by itself, then says it is done.
    chat.finish_turn();
    assert!(chat.snapshot.busy);
    assert_eq!(chat.rows(), begun);
    chat.finish_turn();
    assert!(!chat.snapshot.busy);
    assert_eq!(chat.rows()[2..], [(Role::System, "Goal done.")]);
}

#[test]
fn a_new_goal_is_one_set() {
    let mut chat = Chat::new();
    chat.types("/goal Fix the build");
    assert_eq!(chat.types("/goal Write the docs"), Some(Ok(())));
    assert_eq!(chat.asked("thread/goal/set").len(), 2);
    assert!(chat.asked("thread/goal/clear").is_empty());
    assert_eq!(
        chat.rows()[2..],
        [(Role::User, "/goal Write the docs"), (Role::System, SET)]
    );
    // The same one again changes nothing, so Codex's reports say nothing.
    chat.types("/goal Write the docs");
    assert_eq!(
        chat.rows()[4..],
        [
            (Role::User, "/goal Write the docs"),
            (Role::System, "Goal under way: Write the docs"),
        ]
    );
}

#[test]
fn a_goal_is_shown_paused_resumed_and_cleared() {
    let mut chat = Chat::new();
    chat.types("/goal Fix the build");
    for (typed, said) in [
        ("/goal", "Goal under way: Fix the build"),
        ("/goal pause", PAUSED),
        ("/goal pause", "Goal paused: Fix the build"),
        ("/goal resume", "Goal resumed."),
        ("/goal clear", "Goal cleared."),
        (
            "/goal",
            "No goal is set. Send /goal followed by what to finish.",
        ),
        (
            "/goal clear",
            "No goal is set. Send /goal followed by what to finish.",
        ),
    ] {
        let before = chat.rows().len();
        assert_eq!(chat.types(typed), Some(Ok(())), "{typed}");
        assert_eq!(
            chat.rows()[before..],
            [(Role::User, typed), (Role::System, said)]
        );
    }
}

#[test]
fn goal_commands_work_beside_a_running_turn() {
    for mode in [PromptMode::Steer, PromptMode::Queue] {
        let mut codex = adapter();
        codex
            .receive(turn("turn/started", "one", "inProgress"))
            .unwrap();
        let mut send = |text: &str| {
            let step = codex
                .command(Command::Prompt {
                    text: text.into(),
                    attachments: Vec::new(),
                    mode,
                })
                .unwrap();
            step.writes[0]["method"].as_str().unwrap().to_owned()
        };
        assert_eq!(send("/goal Fix the build"), "thread/goal/set");
        for message in ["/goals", "/goalpost now", "the /goal"] {
            assert!(
                ["turn/steer", "thread/queue/add"].contains(&send(message).as_str()),
                "{message}"
            );
        }
    }
}

/// One typed while Codex works waits its turn, and is sent as a prompt when
/// the work ends first.
#[test]
fn a_goal_command_that_waited_out_the_turn_never_reaches_the_model() {
    let sent = |text: &str, attachments| Command::Prompt {
        text: text.into(),
        attachments,
        mode: PromptMode::Send,
    };
    let mut chat = Chat::new();
    let step = chat
        .codex
        .command(sent("/goal Fix the build", Vec::new()))
        .unwrap();
    chat.take(step);
    assert_eq!(chat.answer, Some(Ok(())));
    assert!(chat.asked("turn/start").is_empty());
    assert_eq!(
        chat.rows(),
        [(Role::User, "/goal Fix the build"), (Role::System, SET)]
    );

    let mut codex = adapter();
    let shot = vec![Attachment::file("/tmp/shot.png")];
    assert!(
        codex
            .command(sent("/goal Fix this", shot))
            .unwrap_err()
            .contains("attachments")
    );
    // A run ends with the turn its prompt starts, so there it is text.
    let run = codex
        .command_for_run(
            crate::model::RunId::new(),
            sent("/goal Fix the build", Vec::new()),
        )
        .unwrap();
    assert_eq!(methods(&run), ["turn/start"]);
}

/// The goal's next turn began before the message arrived, in a Codex that
/// keeps no queue for it.
#[test]
fn a_message_that_meets_the_goals_turn_is_refused_in_plain_words() {
    let mut codex = adapter();
    let mut snapshot = chat::Snapshot::default();
    shown(
        &mut codex,
        &mut snapshot,
        turn("turn/started", "turn-1", "inProgress"),
    );
    let refused = codex.command(Command::Prompt {
        text: "Also check the logs".into(),
        attachments: Vec::new(),
        mode: PromptMode::Send,
    });
    assert_eq!(
        refused.map(|step| step.writes),
        Err(chat::failure::delivery::TURN_BEGAN.into())
    );
}

/// `/goal` typed between two of the goal's turns starts none, so its answer
/// ends the wait for one that the actor shows.
#[test]
fn an_answer_says_again_that_nothing_runs() {
    let cases: [(&[&str], &str, bool); 4] = [
        (&["fixture-goals"], "/goal", true),
        (&["fixture-goals"], "/goal clear", true),
        (&["fixture-goals"], "/goal pause", false),
        (&[], "/goal Fix the build", false),
    ];
    for (markers, typed, taken) in cases {
        let mut chat = Chat::with(markers);
        chat.snapshot.busy = true;
        assert_eq!(chat.types(typed).unwrap().is_ok(), taken, "{typed}");
        assert!(!chat.snapshot.busy, "{typed}");
    }
}

#[test]
fn a_goal_waits_for_the_model_chosen_for_the_next_turn() {
    let mut chat = Chat::new();
    let step = chat
        .codex
        .command(Command::SetModel {
            model: "model".into(),
            reasoning: Some("future-effort".into()),
        })
        .unwrap();
    chat.take(step);
    assert_eq!(chat.types("/goal Fix the build"), Some(Ok(())));
    let methods: Vec<_> = chat
        .asked
        .iter()
        .take(2)
        .map(|frame| frame["method"].as_str().unwrap())
        .collect();
    assert_eq!(methods, ["thread/settings/update", "thread/goal/set"]);
    assert_eq!(chat.asked[0]["params"]["effort"], "future-effort");
    assert_eq!(chat.rows().len(), 2);
}

#[test]
fn a_goal_codex_changes_is_told_once_and_usage_updates_are_silent() {
    let (mut codex, mut snapshot) = (adapter(), chat::Snapshot::default());
    let cleared = json!({"method":"thread/goal/cleared","params":{"threadId":"thread-exact"}});
    for frame in [
        cleared.clone(),
        updated("Fix the build", "active"),
        updated("Fix the build", "active"),
        updated("Fix the build", "usageLimited"),
        updated("Fix the build", "usageLimited"),
        cleared.clone(),
        cleared,
    ] {
        shown(&mut codex, &mut snapshot, frame);
    }
    assert_eq!(
        rows(&snapshot),
        [
            (Role::System, "Goal under way: Fix the build"),
            (
                Role::System,
                "Goal stopped by a usage limit. Once this account has usage again, send /goal resume if the goal hasn't gone on. After moving to another account, send the whole goal again."
            ),
            (Role::System, "Goal cleared."),
        ]
    );
}

#[test]
fn reopening_tells_an_unfinished_goal_once_and_a_finished_one_not_at_all() {
    let mut snapshot = chat::Snapshot::default();
    for _ in 0..2 {
        shown(
            &mut adapter(),
            &mut snapshot,
            updated("Fix the build", "paused"),
        );
    }
    assert_eq!(
        rows(&snapshot),
        [(
            Role::System,
            "Goal paused: Fix the build. Send /goal resume to go on with it."
        )]
    );
    let mut finished = chat::Snapshot::default();
    shown(
        &mut adapter(),
        &mut finished,
        updated("Fix the build", "complete"),
    );
    assert!(rows(&finished).is_empty());
}

/// Codex keeps goals for each account apart. A chat that moved without its
/// goal says so once, whether Codex tells of its goal here before or after.
#[test]
fn a_goal_left_with_another_account_is_told_once() {
    const LEFT: &str = "The goal stayed with the account this chat was on before. \
        Send it again after /goal to set it here: Fix the build";
    let cleared = || {
        json!({"method":"thread/goal/cleared",
            "params":{"threadId":"thread-exact"}})
    };
    let left = |codex: &mut Codex, snapshot: &mut chat::Snapshot| {
        let step = codex.goal_stayed_behind("Fix the build".into());
        crate::chat::runtime::project_events_for_test(snapshot, step.events);
    };
    for told_first in [false, true] {
        let (mut codex, mut snapshot) = (adapter(), chat::Snapshot::default());
        if told_first {
            shown(&mut codex, &mut snapshot, cleared());
        }
        left(&mut codex, &mut snapshot);
        if !told_first {
            assert!(rows(&snapshot).is_empty(), "Codex has yet to say");
            shown(&mut codex, &mut snapshot, cleared());
        }
        shown(&mut codex, &mut snapshot, cleared());
        left(&mut codex, &mut snapshot);
        assert_eq!(rows(&snapshot), [(Role::System, LEFT)]);
    }

    // An earlier one, done on this account, isn't it.
    let (mut codex, mut snapshot) = (adapter(), chat::Snapshot::default());
    left(&mut codex, &mut snapshot);
    shown(
        &mut codex,
        &mut snapshot,
        updated("Check the logs", "complete"),
    );
    assert_eq!(rows(&snapshot), [(Role::System, LEFT)]);

    // Back on the account that has it, or opened without a move.
    let (mut codex, mut snapshot) = (adapter(), chat::Snapshot::default());
    left(&mut codex, &mut snapshot);
    shown(
        &mut codex,
        &mut snapshot,
        updated("Fix the build", "paused"),
    );
    shown(&mut codex, &mut snapshot, cleared());
    assert_eq!(
        rows(&snapshot),
        [
            (
                Role::System,
                "Goal paused: Fix the build. Send /goal resume to go on with it."
            ),
            (Role::System, "Goal cleared.")
        ]
    );
    let mut reopened = chat::Snapshot::default();
    shown(&mut adapter(), &mut reopened, cleared());
    assert!(rows(&reopened).is_empty());
}

#[test]
fn only_a_goal_neither_done_nor_cleared_is_left_unfinished() {
    let mut codex = adapter();
    let mut snapshot = chat::Snapshot::default();
    assert_eq!(codex.stopped_continuity().unfinished_goal(), None);
    for (status, unfinished) in [
        ("active", true),
        ("paused", true),
        ("usageLimited", true),
        ("complete", false),
    ] {
        shown(&mut codex, &mut snapshot, updated("Fix the build", status));
        assert_eq!(
            codex.stopped_continuity().unfinished_goal().as_deref(),
            unfinished.then_some("Fix the build"),
            "{status}"
        );
    }
    shown(
        &mut codex,
        &mut snapshot,
        updated("Fix the build", "active"),
    );
    shown(
        &mut codex,
        &mut snapshot,
        json!({"method":"thread/goal/cleared","params":{"threadId":"thread-exact"}}),
    );
    assert_eq!(codex.stopped_continuity().unfinished_goal(), None);
}

/// Codex starts an active goal's next turn whatever ended the last one, so an
/// interrupt alone would not stop it.
#[test]
fn a_stop_pauses_an_active_goal_and_closing_the_chat_does_not() {
    let mut chat = Chat::new();
    chat.types("/goal Fix the build");
    let closing = chat.codex.command(Command::Interrupt).unwrap();
    assert_eq!(methods(&closing), ["turn/interrupt"]);
    chat.take(closing);
    assert!(chat.snapshot.busy, "the goal goes on after an interrupt");

    let stop = chat.codex.interrupt_by_reader().unwrap();
    assert_eq!(methods(&stop), ["thread/goal/set", "turn/interrupt"]);
    assert_eq!(
        stop.writes[0]["params"],
        json!({"threadId":"thread-exact","status":"paused","origin":"user"})
    );
    chat.take(stop);
    assert!(!chat.snapshot.busy, "nothing restarts");
    assert_eq!(chat.rows()[2..], [(Role::System, PAUSED)]);
    // With the goal paused there is nothing more to stop.
    assert!(chat.codex.interrupt_by_reader().is_err());
}

#[test]
fn a_stop_between_two_turns_pauses_the_goal() {
    let mut codex = adapter();
    codex.receive(updated("Fix the build", "active")).unwrap();
    assert!(!codex.activity.is_busy() && !codex.stop_unconfirmed());
    let stop = codex.interrupt_by_reader().unwrap();
    assert_eq!(methods(&stop), ["thread/goal/set"]);
    // Codex can have begun the next one before the pause reaches it, and that
    // turn is then the stop's too.
    assert!(codex.stop_unconfirmed());
}

#[test]
fn a_stop_right_after_a_goal_is_sent_pauses_it() {
    let mut codex = adapter();
    slash(&mut codex, "/goal Fix the build").unwrap();
    let stop = codex.interrupt_by_reader().unwrap();
    assert_eq!(methods(&stop), ["thread/goal/set"]);
    assert_eq!(stop.writes[0]["params"]["status"], "paused");
}

/// Codex's answer and its report of the change come one after the other.
#[test]
fn a_stop_right_after_a_goal_is_resumed_pauses_it() {
    for answered in [false, true] {
        let mut codex = adapter();
        codex.receive(updated("Fix the build", "paused")).unwrap();
        let resumed = slash(&mut codex, "/goal resume").unwrap();
        if answered {
            codex
                .receive(json!({"id":resumed.writes[0]["id"],
                    "result":{"goal":goal_of("Fix the build", "active")}}))
                .unwrap();
        }
        let stop = codex.interrupt_by_reader().unwrap();
        assert_eq!(methods(&stop), ["thread/goal/set"], "answered: {answered}");
        assert_eq!(stop.writes[0]["params"]["status"], "paused");
    }
}

#[test]
fn a_stop_while_the_goals_model_is_set_keeps_the_goal_from_codex() {
    for (typed, working) in [
        ("/goal Fix the build", false),
        ("/goal Fix the build", true),
        ("/goal resume", false),
    ] {
        let mut codex = adapter();
        codex.receive(updated("Fix the docs", "paused")).unwrap();
        if working {
            codex
                .receive(turn("turn/started", "one", "inProgress"))
                .unwrap();
        }
        codex
            .command(Command::SetModel {
                model: "model".into(),
                reasoning: Some("future-effort".into()),
            })
            .unwrap();
        let asked = slash(&mut codex, typed).unwrap();
        assert_eq!(methods(&asked), ["thread/settings/update"]);
        let stop = codex.interrupt_by_reader().unwrap();
        let interrupts: &[&str] = if working { &["turn/interrupt"] } else { &[] };
        assert_eq!(methods(&stop), interrupts, "{typed}");
        let answered = codex
            .receive(json!({"id":asked.writes[0]["id"],"result":{}}))
            .unwrap();
        assert!(answered.writes.is_empty(), "{typed}");
        assert!(matches!(
            answered.prompt_acknowledgement,
            Some(PromptAcknowledgement::Settled { result: Err(message), .. })
                if message.starts_with("Stopped before Codex had the goal.")
        ));
    }
}

/// A chat in turn "one" of its goal.
fn in_a_goals_turn() -> Codex {
    let mut codex = adapter();
    codex.receive(updated("Fix the build", "active")).unwrap();
    codex
        .receive(turn("turn/started", "one", "inProgress"))
        .unwrap();
    codex
}

/// Turn "one" ends by itself, and Codex starts "two" for the goal.
fn goes_on_to_the_next_turn(codex: &mut Codex) {
    for frame in [
        turn("turn/completed", "one", "completed"),
        turn("turn/started", "two", "inProgress"),
    ] {
        codex.receive(frame).unwrap();
    }
}

#[test]
fn closing_interrupts_the_turn_a_goal_goes_on_to_once() {
    let mut codex = in_a_goals_turn();
    assert!(codex.unstopped_turn_runs());
    let first = codex.interrupt_for_close().unwrap();
    assert_eq!(first.writes[0]["params"]["turnId"], "one");
    assert!(!codex.unstopped_turn_runs());

    goes_on_to_the_next_turn(&mut codex);
    assert!(codex.unstopped_turn_runs());
    // Codex had ended the first turn, which is no error to show.
    let refused = codex
        .receive(json!({"id":first.writes[0]["id"],
            "error":{"code":-32600,"message":"no active turn to interrupt"}}))
        .unwrap();
    assert!(refused.events.is_empty() && refused.writes.is_empty());

    let second = codex.interrupt_for_close().unwrap();
    assert_eq!(methods(&second), ["turn/interrupt"]);
    assert_eq!(second.writes[0]["params"]["turnId"], "two");
    assert!(!codex.unstopped_turn_runs());
    codex
        .receive(turn("turn/completed", "two", "interrupted"))
        .unwrap();
    assert!(!codex.unstopped_turn_runs());
    assert!(
        codex.goals.goes_on(),
        "the goal is left for a reopened chat"
    );
}

#[test]
fn closing_after_a_stop_interrupts_the_goals_next_turn_once() {
    let mut codex = in_a_goals_turn();
    let stop = codex.interrupt_by_reader().unwrap();
    codex.interrupt_for_close().unwrap();
    goes_on_to_the_next_turn(&mut codex);
    let closing = codex.interrupt_for_close().unwrap();
    assert_eq!(closing.writes[0]["params"]["turnId"], "two");
    codex
        .receive(json!({"id":stop.writes[0]["id"],
            "result":{"goal":goal_of("Fix the build", "paused")}}))
        .unwrap();
    // The stop would end this turn too, now that it shows as the goal's.
    assert!(codex.receive(works("two")).unwrap().writes.is_empty());
}

#[test]
fn an_interrupt_refused_while_its_turn_runs_is_said() {
    let mut codex = in_a_goals_turn();
    let step = codex.interrupt_for_close().unwrap();
    let refused = codex
        .receive(json!({"id":step.writes[0]["id"],
            "error":{"code":-32600,"message":"not now"}}))
        .unwrap();
    assert!(
        refused
            .events
            .iter()
            .any(|event| matches!(event, Event::Error { fatal: false, .. }))
    );
}

/// What follows can be a queued message's turn, which goes on.
#[test]
fn a_stop_that_came_after_its_turn_is_said() {
    let mut codex = in_a_goals_turn();
    codex.receive(updated("Fix the build", "paused")).unwrap();
    let stop = codex.interrupt_by_reader().unwrap();
    assert_eq!(methods(&stop), ["turn/interrupt"]);
    goes_on_to_the_next_turn(&mut codex);
    let refused = codex
        .receive(json!({"id":stop.writes[0]["id"],
            "error":{"code":-32600,"message":"no active turn to interrupt"}}))
        .unwrap();
    assert!(
        refused
            .events
            .iter()
            .any(|event| matches!(event, Event::Error { fatal: false, .. }))
    );
}

#[test]
fn an_interrupted_run_and_an_update_pause_the_goal() {
    let run = crate::model::RunId::new();
    let interrupts: [(
        &str,
        fn(&mut Codex, crate::model::RunId) -> Result<Step, String>,
    ); 4] = [
        ("automatic", |codex, run| codex.interrupt_run(run)),
        ("automatic", |codex, run| {
            codex.interrupt_by_owner(Some(run), false)
        }),
        ("automatic", |codex, _| codex.interrupt_for_daemon()),
        ("user", |codex, _| codex.interrupt_interactive_turn()),
    ];
    for (origin, interrupt) in interrupts {
        let mut codex = adapter();
        codex.receive(updated("Fix the build", "active")).unwrap();
        codex
            .receive(turn("turn/started", "one", "inProgress"))
            .unwrap();
        codex.execution.start(
            run,
            Execution {
                request: "cagents-0".into(),
                turn: Some("one".into()),
                early: BTreeMap::new(),
            },
        );
        let step = interrupt(&mut codex, run).unwrap();
        assert_eq!(methods(&step), ["thread/goal/set", "turn/interrupt"]);
        assert_eq!(step.writes[0]["params"]["origin"], origin);
    }
    // One that is over pauses nothing.
    let mut codex = adapter();
    codex.receive(updated("Fix the build", "active")).unwrap();
    assert!(codex.interrupt_run(run).is_err());
    assert!(codex.pending.is_empty());
}

#[test]
fn a_stop_reaches_the_turn_a_goal_had_just_begun() {
    let mut codex = adapter();
    codex.receive(updated("Fix the build", "active")).unwrap();
    codex
        .receive(turn("turn/started", "one", "inProgress"))
        .unwrap();
    let stop = codex.interrupt_by_reader().unwrap();
    for frame in [
        turn("turn/completed", "one", "completed"),
        turn("turn/started", "two", "inProgress"),
    ] {
        codex.receive(frame).unwrap();
    }
    let answered = codex
        .receive(json!({"id":stop.writes[0]["id"],
            "result":{"goal":goal_of("Fix the build", "paused")}}))
        .unwrap();
    // It could be a queued message's, until its first item shows.
    assert!(answered.writes.is_empty());
    let shown = codex.receive(works("two")).unwrap();
    assert_eq!(methods(&shown), ["turn/interrupt"]);
    assert_eq!(shown.writes[0]["params"]["turnId"], "two");
    assert!(!codex.interrupted_turn_ended(), "a close waits for it");
}

/// Codex asks for something during turn "one" of `thread`, and the reader
/// answers with `action`.
fn answered_with(
    codex: &mut Codex,
    thread: &str,
    (method, mut params, action): (&str, Value, &str),
) -> Step {
    params["threadId"] = json!(thread);
    params["turnId"] = json!("one");
    params["itemId"] = json!("tool");
    codex
        .receive(json!({"id":7,"method":method,"params":params}))
        .unwrap();
    let request_id = codex.requests.keys().next().unwrap().clone();
    codex
        .command(Command::Answer {
            request_id,
            action: action.into(),
            answers: Vec::new(),
        })
        .unwrap()
}

/// "Deny and stop the turn" on a command's approval.
fn cancelled() -> (&'static str, Value, &'static str) {
    (
        "item/commandExecution/requestApproval",
        json!({"command":"cargo fetch"}),
        "cancel",
    )
}

/// A chat in turn "one", with the goal as `status` says.
fn working(status: &str) -> Codex {
    let mut codex = adapter();
    codex.receive(updated("Fix the build", status)).unwrap();
    codex
        .receive(turn("turn/started", "one", "inProgress"))
        .unwrap();
    codex
}

/// Codex ends the turn but keeps the goal, and goes on with it after the next
/// message.
#[test]
fn a_stop_chosen_on_an_approval_pauses_the_goal() {
    let positional = json!({"command":"cargo fetch","availableDecisions":["accept","cancel"]});
    for asked in [
        cancelled(),
        (
            "item/commandExecution/requestApproval",
            positional,
            "decision-1",
        ),
        ("item/fileChange/requestApproval", json!({}), "cancel"),
    ] {
        let mut codex = working("active");
        let step = answered_with(&mut codex, "thread-exact", asked);
        // Codex takes the pause first, so the turn that ends finds it.
        assert_eq!(step.writes.len(), 2);
        assert_eq!(step.writes[0]["method"], "thread/goal/set");
        assert_eq!(
            step.writes[0]["params"],
            json!({"threadId":"thread-exact","status":"paused","origin":"user"})
        );
        assert_eq!(
            step.writes[1],
            json!({"id":7,"result":{"decision":"cancel"}})
        );
        // The answer ends the turn, so no interrupt has to.
        let paused = codex
            .receive(json!({"id":step.writes[0]["id"],
                "result":{"goal":goal_of("Fix the build", "paused")}}))
            .unwrap();
        assert!(paused.writes.is_empty());
        codex.receive(updated("Fix the build", "paused")).unwrap();
        codex
            .receive(turn("turn/completed", "one", "interrupted"))
            .unwrap();
        assert!(!codex.goals.goes_on() && !codex.stop_unconfirmed());
    }
}

#[test]
fn an_answer_that_stops_no_goal_only_answers() {
    let (command, params, _) = cancelled();
    let form = json!({"mode":"form","message":"Your name?","serverName":"names",
        "requestedSchema":{"type":"object","properties":{"name":{"type":"string"}}}});
    for (thread, status, asked) in [
        ("thread-exact", "active", (command, params, "decline")),
        // The turn goes on after this one.
        (
            "thread-exact",
            "active",
            ("mcpServer/elicitation/request", form, "cancel"),
        ),
        ("thread-exact", "paused", cancelled()),
        // It ends the subagent's turn.
        ("child-exact", "active", cancelled()),
    ] {
        let mut codex = working(status);
        codex
            .discover_child(
                "child-exact",
                &json!({"status":"running"}),
                &mut Step::default(),
            )
            .unwrap();
        let step = answered_with(&mut codex, thread, asked);
        assert_eq!(step.writes.len(), 1, "{thread} {status}");
        assert_eq!(step.writes[0]["id"], 7);
        assert!(!codex.stop_unconfirmed());
        assert_eq!(codex.goals.goes_on(), status == "active");
    }
}

/// The answer to the approval goes in any case.
#[test]
fn a_goal_not_paused_by_an_approvals_stop_is_said() {
    let said = |step: &Step| {
        step.events.iter().any(|event| {
            matches!(event, Event::Error { message, fatal: false }
                if message.starts_with("Codex couldn't pause the goal"))
        })
    };
    let mut codex = working("active");
    let step = answered_with(&mut codex, "thread-exact", cancelled());
    assert!(!said(&step));
    let refused = codex
        .receive(json!({"id":step.writes[0]["id"],
            "error":{"code":-32600,"message":"the database is locked"}}))
        .unwrap();
    assert!(said(&refused));

    let mut codex = working("active");
    for request in 0..MAX_PENDING {
        codex
            .pending
            .insert(format!("other-{request}"), Pending::Other);
    }
    let step = answered_with(&mut codex, "thread-exact", cancelled());
    assert_eq!(step.writes.len(), 1);
    assert_eq!(step.writes[0]["result"]["decision"], "cancel");
    assert!(said(&step));
}

#[test]
fn an_approvals_stop_after_another_stop_interrupts_nothing_more() {
    let mut codex = working("active");
    let first = codex.interrupt_by_reader().unwrap();
    let second = answered_with(&mut codex, "thread-exact", cancelled());
    for stop in [first, second] {
        let answered = codex
            .receive(json!({"id":stop.writes[0]["id"],
                "result":{"goal":goal_of("Fix the build", "paused")}}))
            .unwrap();
        assert!(answered.writes.is_empty());
    }
    assert!(!codex.stop_unconfirmed());
}

#[test]
fn an_approvals_stop_keeps_back_a_goal_that_waits_for_its_model() {
    let mut codex = working("paused");
    codex
        .command(Command::SetModel {
            model: "model".into(),
            reasoning: Some("future-effort".into()),
        })
        .unwrap();
    let asked = slash(&mut codex, "/goal Fix the docs").unwrap();
    assert_eq!(methods(&asked), ["thread/settings/update"]);
    let step = answered_with(&mut codex, "thread-exact", cancelled());
    assert_eq!(step.writes.len(), 1);
    let answered = codex
        .receive(json!({"id":asked.writes[0]["id"],"result":{}}))
        .unwrap();
    assert!(answered.writes.is_empty(), "the goal stays unsent");
}

/// Codex's answer can overtake what it announced before.
#[test]
fn a_stop_ends_a_goals_turn_announced_only_after_its_answer() {
    for (first, runs, ends) in [
        ("reasoning", false, true),
        ("reasoning", true, true),
        ("agentMessage", false, true),
        ("userMessage", false, false),
    ] {
        let mut codex = adapter();
        codex.receive(updated("Fix the build", "active")).unwrap();
        if runs {
            codex
                .receive(turn("turn/started", "one", "inProgress"))
                .unwrap();
        }
        let stop = codex.interrupt_by_reader().unwrap();
        let answered = codex
            .receive(json!({"id":stop.writes[0]["id"],
                "result":{"goal":goal_of("Fix the build", "paused")}}))
            .unwrap();
        assert!(answered.writes.is_empty());
        assert!(!codex.stop_unconfirmed());
        if runs {
            codex
                .receive(turn("turn/completed", "one", "completed"))
                .unwrap();
        }
        codex
            .receive(turn("turn/started", "two", "inProgress"))
            .unwrap();
        assert!(codex.stop_unconfirmed(), "a message could end with it");
        let shown = codex.receive(item(first, "two")).unwrap();
        assert_eq!(
            methods(&shown).contains(&"turn/interrupt"),
            ends,
            "{first}, one runs: {runs}"
        );
        assert!(!codex.stop_unconfirmed());
        // It was that one's only.
        codex
            .receive(turn("turn/completed", "two", "completed"))
            .unwrap();
        codex
            .receive(turn("turn/started", "three", "inProgress"))
            .unwrap();
        assert!(!codex.stop_unconfirmed());
    }

    // The reader has the goal go on.
    let mut codex = adapter();
    codex.receive(updated("Fix the build", "active")).unwrap();
    let stop = codex.interrupt_by_reader().unwrap();
    codex
        .receive(json!({"id":stop.writes[0]["id"],
            "result":{"goal":goal_of("Fix the build", "paused")}}))
        .unwrap();
    slash(&mut codex, "/goal resume").unwrap();
    codex
        .receive(turn("turn/started", "two", "inProgress"))
        .unwrap();
    assert!(!codex.stop_unconfirmed());
}

/// Who the marker of `ended`, a turn that ended interrupted, says stopped it,
/// after `frames`, and whether they had an interrupt sent to it.
fn stopper(
    codex: &mut Codex,
    stops: &mut StopAttribution,
    frames: &[Value],
    ended: &str,
) -> (Option<StopCause>, bool) {
    let marker = stopped_id(ended);
    let end = turn("turn/completed", ended, "interrupted");
    let (mut said, mut interrupted) = (None, false);
    for frame in frames.iter().chain([&end]) {
        let mut step = codex.receive(frame.clone()).unwrap();
        interrupted |= step
            .writes
            .iter()
            .any(|write| write["method"] == "turn/interrupt" && write["params"]["turnId"] == ended);
        stops.attribute_events(&mut step.events, codex.stop_reach(), |_, _| {});
        for event in &step.events {
            if let Event::Item(item) = event
                && item.id == marker
            {
                said = Some(crate::chat::stop_cause(&item.content));
            }
        }
    }
    let said = said.expect("the interrupted turn has a marker");
    (said, interrupted)
}

/// A goal can have begun its next turn before the stop reached it. That turn is
/// the stop's too, and says who asked. One a queued message began isn't, nor is
/// one of a goal that goes on because Codex refused to pause it.
#[test]
fn a_goals_turn_begun_before_the_stop_reached_it_says_who_stopped_it() {
    let lead = StopCause::agent("lead");
    for runs in [false, true] {
        for (first, answer_first, refused, reached) in [
            (Some("reasoning"), true, false, true),
            (Some("reasoning"), false, false, true),
            (Some("userMessage"), true, false, false),
            (Some("userMessage"), false, false, false),
            // Codex's own window stops it before it shows whose it is.
            (None, true, false, false),
            (Some("reasoning"), true, true, false),
            (Some("userMessage"), true, true, false),
            (Some("userMessage"), false, true, false),
            (Some("reasoning"), false, true, false),
        ] {
            let mut codex = adapter();
            let mut stops = StopAttribution::default();
            codex.receive(updated("Fix the build", "active")).unwrap();
            if runs {
                codex
                    .receive(turn("turn/started", "one", "inProgress"))
                    .unwrap();
            }
            let stop = codex.interrupt_by_reader().unwrap();
            stops.note_stop(Some(lead.clone()), runs);
            let id = &stop.writes[0]["id"];
            let answer = if refused {
                json!({"id":id, "error":{"code":-32600,"message":"the database is locked"}})
            } else {
                json!({"id":id, "result":{"goal":goal_of("Fix the build", "paused")}})
            };
            let mut frames = Vec::new();
            if runs {
                frames.push(turn("turn/completed", "one", "completed"));
            }
            frames.push(turn("turn/started", "two", "inProgress"));
            frames.extend(first.map(|kind| item(kind, "two")));
            frames.insert(if answer_first { 0 } else { frames.len() }, answer);
            assert_eq!(
                stopper(&mut codex, &mut stops, &frames, "two"),
                (reached.then(|| lead.clone()), reached),
                "one runs: {runs}, {first:?}, answered first: {answer_first}, refused: {refused}"
            );
        }
    }
}

/// A stop that reached no turn names none a goal taken up again begins, though
/// Codex's own window stops that one.
#[test]
fn a_stop_that_reached_no_turn_names_none_of_a_resumed_goal() {
    let mut codex = adapter();
    let mut stops = StopAttribution::default();
    codex.receive(updated("Fix the build", "active")).unwrap();
    let stop = codex.interrupt_by_reader().unwrap();
    stops.note_stop(Some(StopCause::agent("lead")), false);
    codex
        .receive(json!({"id":stop.writes[0]["id"],
            "result":{"goal":goal_of("Fix the build", "paused")}}))
        .unwrap();
    slash(&mut codex, "/goal resume").unwrap();
    let later = [
        turn("turn/started", "two", "inProgress"),
        item("reasoning", "two"),
    ];
    assert_eq!(
        stopper(&mut codex, &mut stops, &later, "two"),
        (None, false)
    );
}

/// Stopped between two turns, a goal can still have begun one, but the reader's
/// own message begins another.
#[test]
fn a_message_sent_after_a_stop_between_turns_keeps_its_turn() {
    let mut codex = adapter();
    codex.receive(updated("Fix the build", "active")).unwrap();
    let stop = codex.interrupt_by_reader().unwrap();
    codex
        .receive(json!({"id":stop.writes[0]["id"],
            "result":{"goal":goal_of("Fix the build", "paused")}}))
        .unwrap();
    let message = codex
        .command(Command::Prompt {
            text: "Go on".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        })
        .unwrap();
    assert_eq!(methods(&message), ["turn/start"]);
    codex
        .receive(turn("turn/started", "two", "inProgress"))
        .unwrap();
    let shown = codex.receive(item("agentMessage", "two")).unwrap();
    assert!(!methods(&shown).contains(&"turn/interrupt"));
    assert!(!codex.stop_unconfirmed());
}

/// Another client has the goal go on, so its turn isn't one the stop missed.
#[test]
fn a_goal_another_client_sets_going_after_a_stop_keeps_its_turn() {
    for (between, objective) in [
        (Some(updated("Fix the build", "paused")), "Fix the build"),
        (Some(updated("Fix the build", "paused")), "Fix the docs"),
        // The answer overtook the usage update before the pause.
        (None, "Fix the build"),
    ] {
        let resumed = between.is_some();
        let mut codex = adapter();
        codex.receive(updated("Fix the build", "active")).unwrap();
        let stop = codex.interrupt_by_reader().unwrap();
        codex
            .receive(json!({"id":stop.writes[0]["id"],
                "result":{"goal":goal_of("Fix the build", "paused")}}))
            .unwrap();
        for frame in between.into_iter().chain([updated(objective, "active")]) {
            codex.receive(frame).unwrap();
        }
        codex
            .receive(turn("turn/started", "two", "inProgress"))
            .unwrap();
        assert_eq!(codex.stop_unconfirmed(), !resumed, "{objective}");
        let shown = codex.receive(works("two")).unwrap();
        assert_eq!(
            methods(&shown).contains(&"turn/interrupt"),
            !resumed,
            "{objective}"
        );
    }
}

/// The answer to the stop can overtake Codex's report of the `/goal` before it.
#[test]
fn a_late_report_of_a_goal_stopped_since_does_not_keep_its_turn() {
    for (before, typed) in [
        (Some("paused"), "/goal resume"),
        (None, "/goal Fix the build"),
    ] {
        let mut codex = adapter();
        if let Some(status) = before {
            codex.receive(updated("Fix the build", status)).unwrap();
        }
        slash(&mut codex, typed).unwrap();
        let stop = codex.interrupt_by_reader().unwrap();
        codex
            .receive(json!({"id":stop.writes[0]["id"],
                "result":{"goal":goal_of("Fix the build", "paused")}}))
            .unwrap();
        for frame in [
            updated("Fix the build", "active"),
            updated("Fix the build", "paused"),
            turn("turn/started", "one", "inProgress"),
        ] {
            codex.receive(frame).unwrap();
        }
        let shown = codex.receive(works("one")).unwrap();
        assert!(methods(&shown).contains(&"turn/interrupt"), "{typed}");
    }
}

/// Codex can compact the conversation before it takes up a turn's message.
#[test]
fn a_compaction_does_not_tell_whose_turn_it_is() {
    for (first, ends) in [("reasoning", true), ("userMessage", false)] {
        let mut codex = adapter();
        codex.receive(updated("Fix the build", "active")).unwrap();
        let stop = codex.interrupt_by_reader().unwrap();
        codex
            .receive(turn("turn/started", "two", "inProgress"))
            .unwrap();
        codex.receive(item("contextCompaction", "two")).unwrap();
        let answered = codex
            .receive(json!({"id":stop.writes[0]["id"],
                "result":{"goal":goal_of("Fix the build", "paused")}}))
            .unwrap();
        assert!(answered.writes.is_empty(), "nothing says yet");
        let shown = codex.receive(item(first, "two")).unwrap();
        assert_eq!(methods(&shown).contains(&"turn/interrupt"), ends, "{first}");
    }
}

/// The reader has Codex work on the goal again, whatever becomes of the stop.
#[test]
fn a_goal_typed_after_a_stop_keeps_its_turn() {
    for typed in ["/goal resume", "/goal Fix the docs"] {
        for answers in [true, false] {
            let mut codex = adapter();
            codex.receive(updated("Fix the build", "active")).unwrap();
            let stop = codex.interrupt_by_reader().unwrap();
            slash(&mut codex, typed).unwrap();
            codex
                .receive(turn("turn/started", "two", "inProgress"))
                .unwrap();
            codex.receive(works("two")).unwrap();
            let settled = if answers {
                codex
                    .receive(json!({"id":stop.writes[0]["id"],
                        "result":{"goal":goal_of("Fix the build", "paused")}}))
                    .unwrap()
            } else {
                let deadline = codex.outcome_deadline().unwrap();
                codex.expire_outcome(deadline).unwrap()
            };
            assert!(settled.writes.is_empty(), "{typed}, answers: {answers}");
            assert!(
                !settled
                    .events
                    .iter()
                    .any(|event| matches!(event, Event::Error { .. }))
            );
            assert!(!codex.stop_unconfirmed());
        }
    }
}

/// What is sent waits for that turn anyway, and Codex may be busy ending it.
#[test]
fn a_stop_is_not_given_up_while_its_own_turn_runs() {
    let mut codex = adapter();
    codex.receive(updated("Fix the build", "active")).unwrap();
    codex
        .receive(turn("turn/started", "one", "inProgress"))
        .unwrap();
    codex.interrupt_by_reader().unwrap();
    assert_eq!(codex.outcome_deadline(), None);
    codex
        .receive(turn("turn/completed", "one", "interrupted"))
        .unwrap();
    let deadline = codex.outcome_deadline().unwrap();
    let given_up = codex.expire_outcome(deadline).unwrap();
    assert!(given_up.writes.is_empty());
    // The goal may still go on, so another stop asks again.
    let again = codex.interrupt_by_reader().unwrap();
    assert_eq!(methods(&again), ["thread/goal/set"]);
    assert!(codex.outcome_deadline().is_some());
}

/// Neither wait hides the other's end.
#[test]
fn a_stop_and_an_edited_copy_are_each_given_up_in_their_own_time() {
    let mut codex = adapter();
    codex.receive(updated("Fix the build", "active")).unwrap();
    codex
        .branch_before("one/message/input/0", "Edited")
        .unwrap();
    let copy = codex.outcome_deadline().unwrap();
    codex
        .receive(turn("turn/started", "two", "inProgress"))
        .unwrap();
    codex.interrupt_by_reader().unwrap();
    codex
        .receive(turn("turn/completed", "two", "interrupted"))
        .unwrap();
    let stop = codex.outcome_deadline().unwrap();
    assert!(stop < copy);
    assert!(codex.expire_outcome(stop).unwrap().branched.is_none());
    assert_eq!(codex.outcome_deadline(), Some(copy));
    let given_up = codex.expire_outcome(copy).unwrap();
    assert!(matches!(given_up.branched, Some(Err(_))));
}

/// The stop names its turn once, whichever way it does.
#[test]
fn a_stop_held_for_its_turn_interrupts_it_once() {
    let mut codex = adapter();
    codex.receive(updated("Fix the build", "active")).unwrap();
    let sent = codex
        .command(Command::Prompt {
            text: "And the docs".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        })
        .unwrap();
    let stop = codex.interrupt_by_reader().unwrap();
    assert_eq!(methods(&stop), ["thread/goal/set"]);
    let started = codex
        .receive(json!({"id":sent.writes[0]["id"],
            "result":{"turn":{"id":"one","status":"inProgress","items":[]}}}))
        .unwrap();
    assert_eq!(
        methods(&started)
            .iter()
            .filter(|method| **method == "turn/interrupt")
            .count(),
        1
    );
    codex
        .receive(turn("turn/started", "one", "inProgress"))
        .unwrap();
    let paused = codex
        .receive(json!({"id":stop.writes[0]["id"],
            "result":{"goal":goal_of("Fix the build", "paused")}}))
        .unwrap();
    assert!(paused.writes.is_empty());
}

/// Nothing is left to pause where the goal ended first.
#[test]
fn a_pause_codex_refuses_is_said() {
    for (reason, told) in [
        ("the database is locked", true),
        ("cannot update goal for thread one: no goal exists", false),
    ] {
        let mut codex = adapter();
        codex.receive(updated("Fix the build", "active")).unwrap();
        let stop = codex.interrupt_by_reader().unwrap();
        let answered = codex
            .receive(json!({"id":stop.writes[0]["id"],"error":{"code":-32600,"message":reason}}))
            .unwrap();
        assert_eq!(
            answered.events.iter().any(|event| matches!(
                event,
                Event::Error { message, fatal: false } if message.contains(reason)
            )),
            told
        );
    }
}

/// Codex answers a call directly and reports its change through the thread's
/// own queue, after a usage update that still has the old status.
#[test]
fn a_late_usage_update_does_not_undo_a_pause() {
    for answer_first in [true, false] {
        let (mut codex, mut snapshot) = (adapter(), chat::Snapshot::default());
        shown(
            &mut codex,
            &mut snapshot,
            updated("Fix the build", "active"),
        );
        let asked = slash(&mut codex, "/goal pause").unwrap();
        let answer = json!({"id":asked.writes[0]["id"],
            "result":{"goal":goal_of("Fix the build", "paused")}});
        let mut frames = vec![
            updated("Fix the build", "active"),
            updated("Fix the build", "paused"),
        ];
        frames.insert(if answer_first { 0 } else { 2 }, answer);
        for frame in frames {
            shown(&mut codex, &mut snapshot, frame);
        }
        assert_eq!(
            rows(&snapshot),
            [
                (Role::System, "Goal under way: Fix the build"),
                (Role::User, "/goal pause"),
                (Role::System, PAUSED),
            ],
            "answer first: {answer_first}"
        );
        assert!(!codex.goals.is("active"));
    }
}

#[test]
fn a_goal_codex_cannot_take_says_why() {
    // An older Codex doesn't know the calls.
    let mut older = Chat::with(&[]);
    let refused = Err("This version of Codex has no goals. Update Codex to use /goal.".to_owned());
    for typed in ["/goal Fix the build", "/goal", "/goal clear"] {
        assert_eq!(older.types(typed), Some(refused.clone()));
    }
    assert!(older.rows().is_empty(), "the composer still has the text");

    let none = Err("No goal is set. Send /goal followed by what to finish.".to_owned());
    assert_eq!(Chat::new().types("/goal pause"), Some(none));

    let mut codex = adapter();
    let asked = slash(&mut codex, "/goal Fix the build").unwrap();
    assert!(
        slash(&mut codex, "/goal")
            .unwrap_err()
            .contains("still answering the last /goal")
    );
    let answered = codex
        .receive(json!({"id":asked.writes[0]["id"],
            "error":{"code":-32600,"message":"goals feature is disabled"}}))
        .unwrap();
    assert!(matches!(
        answered.prompt_acknowledgement,
        Some(PromptAcknowledgement::Settled { result: Err(message), .. })
            if message == "Goals are turned off in this account's Codex settings."
    ));

    // These are refused before anything is sent.
    let long = format!("/goal {}", "x".repeat(MAX_OBJECTIVE + 1));
    assert!(slash(&mut codex, &long).unwrap_err().contains("4,000"));
    assert!(slash(&mut codex, "/goal edit").is_err());
    assert!(slash(&mut codex, "/review").is_err());
    let attached = codex.goal_command(
        "/goal Fix this",
        &[Attachment::file("/tmp/shot.png")],
        &mut Step::default(),
    );
    assert!(attached.unwrap_err().contains("attachments"));
    codex.receive(updated("Fix the build", "complete")).unwrap();
    assert!(slash(&mut codex, "/goal resume").is_err());
    assert!(codex.pending.is_empty());
}

/// What cagents sends by itself once an account has usage again.
fn carry_on(codex: &mut Codex) -> Step {
    codex
        .command(Command::Prompt {
            text: chat::CONTINUE_PAST_LIMIT.into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        })
        .unwrap()
}

fn item(kind: &str, turn: &str) -> Value {
    json!({"method":"item/started","params":{"threadId":"thread-exact","turnId":turn,
        "item":{"type":kind,"id":"item","text":"","content":[],"summary":[]}}})
}

/// A chat whose goal a usage limit stopped, in a turn whose first item was
/// `first`.
fn limited(first: Option<&str>) -> Codex {
    let mut codex = adapter();
    let frames = [
        Some(updated("Fix the build", "active")),
        Some(turn("turn/started", "one", "inProgress")),
        first.map(|kind| item(kind, "one")),
        Some(updated("Fix the build", "usageLimited")),
        Some(turn("turn/completed", "one", "failed")),
    ];
    for frame in frames.into_iter().flatten() {
        codex.receive(frame).unwrap();
    }
    codex
}

fn refused(asked: &Step) -> Value {
    json!({"id":asked.writes[0]["id"],
        "error":{"code":-32600,"message":"cannot update goal: no goal exists"}})
}

#[test]
fn a_goal_goes_on_after_a_usage_limit() {
    // One refused at once shows nothing of its turn.
    for first in [None, Some("reasoning")] {
        let mut codex = limited(first);
        let step = carry_on(&mut codex);
        assert_eq!(methods(&step), ["thread/goal/set"], "{first:?}");
        assert_eq!(
            step.writes[0]["params"],
            json!({"threadId":"thread-exact","status":"active","origin":"automatic"})
        );
        let answered = codex
            .receive(json!({"id":step.writes[0]["id"],
                "result":{"goal":goal_of("Fix the build", "active")}}))
            .unwrap();
        assert!(answered.writes.is_empty(), "no ordinary turn as well");
        let mut snapshot = chat::Snapshot::default();
        for frame in [
            // Codex tells its usage first, with the status it had.
            updated("Fix the build", "usageLimited"),
            updated("Fix the build", "active"),
            turn("turn/started", "two", "inProgress"),
        ] {
            shown(&mut codex, &mut snapshot, frame);
        }
        assert_eq!(rows(&snapshot), [(Role::System, "Goal resumed.")]);
        assert!(snapshot.busy);
    }
}

#[test]
fn only_a_goal_the_limit_stopped_goes_on_by_itself() {
    for status in ["paused", "blocked", "budgetLimited", "complete", "active"] {
        let mut codex = limited(None);
        codex.receive(updated("Fix the build", status)).unwrap();
        assert_eq!(methods(&carry_on(&mut codex)), ["turn/start"], "{status}");
    }
    let mut cleared = limited(None);
    cleared
        .receive(json!({"method":"thread/goal/cleared","params":{"threadId":"thread-exact"}}))
        .unwrap();
    assert_eq!(methods(&carry_on(&mut cleared)), ["turn/start"]);

    // Nor does a message of the person's start it.
    let mut codex = limited(None);
    let step = codex
        .command(Command::Prompt {
            text: "What is left?".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        })
        .unwrap();
    assert_eq!(methods(&step), ["turn/start"]);
}

/// The person stopped it, though the limit was reported before the pause.
#[test]
fn a_goal_with_a_stop_unanswered_does_not_go_on_by_itself() {
    let mut codex = adapter();
    codex.receive(updated("Fix the build", "active")).unwrap();
    codex.interrupt_by_reader().unwrap();
    codex
        .receive(updated("Fix the build", "usageLimited"))
        .unwrap();
    let refused = codex.command(Command::Prompt {
        text: chat::CONTINUE_PAST_LIMIT.into(),
        attachments: Vec::new(),
        mode: PromptMode::Send,
    });
    assert!(refused.err().unwrap().contains("still stopping"));

    // Nor once the stop is given up, as for a goal that was paused.
    let deadline = codex.outcome_deadline().unwrap();
    codex.expire_outcome(deadline).unwrap();
    assert_eq!(methods(&carry_on(&mut codex)), ["turn/start"]);
}

/// The person had it go on after the stop, which Codex never answered.
#[test]
fn a_goal_set_going_after_an_unanswered_stop_goes_on_by_itself() {
    let mut codex = adapter();
    codex.receive(updated("Fix the build", "active")).unwrap();
    codex.interrupt_by_reader().unwrap();
    let resumed = slash(&mut codex, "/goal resume").unwrap();
    codex
        .receive(json!({"id":resumed.writes[0]["id"],
            "result":{"goal":goal_of("Fix the build", "active")}}))
        .unwrap();
    let deadline = codex.outcome_deadline().unwrap();
    codex.expire_outcome(deadline).unwrap();
    codex
        .receive(updated("Fix the build", "usageLimited"))
        .unwrap();
    assert_eq!(methods(&carry_on(&mut codex)), ["thread/goal/set"]);
}

/// An adapter that fails to read an answer ends the chat.
#[test]
fn a_message_that_cannot_go_in_the_goals_place_is_said() {
    let mut codex = limited(None);
    let asked = carry_on(&mut codex);
    codex.direct_input = false;
    let mut snapshot = chat::Snapshot {
        busy: true,
        ..Default::default()
    };
    let mut step = codex.receive(refused(&asked)).unwrap();
    assert!(step.writes.is_empty());
    assert!(step.events.iter().any(|event| matches!(
        event,
        Event::Error { message, fatal: false } if message.contains("direct input")
    )));
    crate::chat::runtime::project_events_for_test(&mut snapshot, std::mem::take(&mut step.events));
    assert!(!snapshot.busy);
}

#[test]
fn a_message_the_limit_stopped_is_answered_rather_than_the_goal() {
    // From Codex's queue.
    let mut codex = limited(Some("userMessage"));
    assert_eq!(methods(&carry_on(&mut codex)), ["turn/start"]);

    // Sent here, and refused before anything showed.
    let mut codex = limited(None);
    let sent = codex
        .command(Command::Prompt {
            text: "What is left?".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        })
        .unwrap();
    for frame in [
        turn("turn/started", "two", "inProgress"),
        json!({"id":sent.writes[0]["id"],"result":{"turn":{"id":"two","status":"inProgress","items":[]}}}),
        turn("turn/completed", "two", "failed"),
    ] {
        codex.receive(frame).unwrap();
    }
    assert_eq!(methods(&carry_on(&mut codex)), ["turn/start"]);
}

#[test]
fn a_reopened_chat_tells_its_goals_turn_from_a_message() {
    for (first, asked) in [
        ("reasoning", "thread/goal/set"),
        ("userMessage", "turn/start"),
    ] {
        let mut codex = adapter();
        codex
            .receive(updated("Fix the build", "usageLimited"))
            .unwrap();
        let page = json!({"data":[{"id":"one","items":[
            {"type":"contextCompaction","id":"compacted"},{"type":first,"id":"item"}]}]});
        codex.observe_latest_turn_page(&page, codex.latest_turn_evidence + 1);
        assert_eq!(methods(&carry_on(&mut codex)), [asked], "{first}");
    }
}

#[test]
fn a_goal_codex_does_not_take_up_again_leaves_the_message() {
    let over_budget = |asked: &Step| {
        json!({"id":asked.writes[0]["id"],
            "result":{"goal":goal_of("Fix the build", "budgetLimited")}})
    };
    let answers: [fn(&Step) -> Value; 2] = [refused, over_budget];
    for answer in answers {
        let mut codex = limited(None);
        let asked = carry_on(&mut codex);
        let step = codex.receive(answer(&asked)).unwrap();
        assert_eq!(methods(&step), ["turn/start"]);
        assert_eq!(
            step.writes[0]["params"]["input"][0]["text"],
            chat::CONTINUE_PAST_LIMIT
        );
        assert!(
            !step
                .events
                .iter()
                .any(|event| matches!(event, Event::Error { .. }))
        );
        assert!(!codex.goals.goes_on());
    }
}

#[test]
fn a_stop_before_the_goal_goes_on_again_is_kept() {
    // The person's, which pauses the goal as well.
    let mut codex = limited(None);
    let asked = carry_on(&mut codex);
    let stop = codex.interrupt_by_reader().unwrap();
    assert_eq!(methods(&stop), ["thread/goal/set"]);
    assert_eq!(stop.writes[0]["params"]["status"], "paused");
    assert!(codex.receive(refused(&asked)).unwrap().writes.is_empty());

    // A close, which leaves the goal alone.
    let mut codex = limited(None);
    let asked = carry_on(&mut codex);
    assert!(codex.command(Command::Interrupt).unwrap().writes.is_empty());
    let mut snapshot = chat::Snapshot {
        busy: true,
        ..Default::default()
    };
    let answered = shown(&mut codex, &mut snapshot, refused(&asked));
    assert!(answered.writes.is_empty());
    assert!(!snapshot.busy, "nothing holds the close");
}

/// What a pick says where no goal takes it.
const WAITS: &str =
    "Model/reasoning selection will apply to your next new turn, not the running turn";

fn offer_models(codex: &mut Codex) {
    for id in ["next-model", "last-model"] {
        codex.models.push(Model {
            id: id.into(),
            label: id.into(),
            reasoning: vec!["high".into()],
        });
    }
}

/// A chat whose thread has "model" and whose goal Codex reports as `status`.
fn with_goal(status: &str) -> Codex {
    let mut codex = adapter();
    offer_models(&mut codex);
    codex.effective_model = Some("model".into());
    codex.effective_reasoning = Some("future-effort".into());
    codex.receive(updated("Fix the build", status)).unwrap();
    codex
}

fn pick(codex: &mut Codex, model: &str) -> Step {
    codex
        .command(Command::SetModel {
            model: model.into(),
            reasoning: Some("high".into()),
        })
        .unwrap()
}

/// All that a pick may ask of the thread: no sandbox, approval or permission.
fn only_model(model: &str) -> Value {
    json!({"threadId":"thread-exact","model":model,"effort":"high"})
}

/// The parameters of each change `step` asks of the thread's settings.
fn thread_settings(step: &Step) -> Vec<Value> {
    step.writes
        .iter()
        .filter(|frame| frame["method"] == "thread/settings/update")
        .map(|frame| frame["params"].clone())
        .collect()
}

/// Codex's answer to the change of settings in `step`.
fn settings_answer(step: &Step, refused: Option<&str>) -> Value {
    let id = sent_request(step, "thread/settings/update").unwrap();
    match refused {
        Some(message) => json!({"id":id,"error":{"code":-32600,"message":message}}),
        None => json!({"id":id,"result":{}}),
    }
}

fn settings_updated(model: &str) -> Value {
    json!({"method":"thread/settings/updated","params":{"threadId":"thread-exact",
        "threadSettings":{"model":model,"effort":"high"}}})
}

fn status_text(step: &Step) -> Option<&str> {
    step.events.iter().rev().find_map(|event| match event {
        Event::Status { detail, .. } => Some(detail.as_str()),
        _ => None,
    })
}

fn errors(step: &Step) -> Vec<&str> {
    step.events
        .iter()
        .filter_map(|event| match event {
            Event::Error { message, .. } => Some(message.as_str()),
            _ => None,
        })
        .collect()
}

/// The model of the turn a message sent now would start.
fn sent_model(codex: &mut Codex) -> Value {
    let step = codex
        .command(Command::Prompt {
            text: "And the docs".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        })
        .unwrap();
    assert_eq!(methods(&step), ["turn/start"]);
    step.writes[0]["params"]["model"].clone()
}

#[test]
fn a_model_picked_during_a_goal_runs_its_next_turn() {
    for running in [true, false] {
        let mut codex = with_goal("active");
        codex
            .receive(turn("turn/started", "one", "inProgress"))
            .unwrap();
        if !running {
            codex
                .receive(turn("turn/completed", "one", "completed"))
                .unwrap();
        }
        let picked = pick(&mut codex, "next-model");
        assert_eq!(thread_settings(&picked), [only_model("next-model")]);
        assert_eq!(
            status_text(&picked),
            Some("Model/reasoning selection will apply from the goal's next turn")
        );
        let answered = codex.receive(settings_answer(&picked, None)).unwrap();
        assert!(answered.events.is_empty() && answered.writes.is_empty());
        codex.receive(settings_updated("next-model")).unwrap();
        if running {
            assert_eq!(codex.running_model.as_deref(), Some("model"));
            codex
                .receive(turn("turn/completed", "one", "completed"))
                .unwrap();
        }
        codex
            .receive(turn("turn/started", "two", "inProgress"))
            .unwrap();
        assert_eq!(codex.running_model.as_deref(), Some("next-model"));
        assert_eq!(codex.running_reasoning.as_deref(), Some("high"));
        codex
            .receive(turn("turn/completed", "two", "completed"))
            .unwrap();
        assert_eq!(sent_model(&mut codex), "next-model");
    }
}

#[test]
fn a_goal_takes_the_picked_model_over_the_wire() {
    let mut chat = Chat::new();
    offer_models(&mut chat.codex);
    chat.types("/goal Fix the build");
    let picked = pick(&mut chat.codex, "next-model");
    chat.take(picked);
    assert_eq!(
        chat.asked("thread/settings/update"),
        [&only_model("next-model")]
    );
    assert_ne!(chat.codex.running_model.as_deref(), Some("next-model"));
    chat.finish_turn();
    assert!(chat.snapshot.busy, "Codex began the goal's next turn");
    assert_eq!(chat.codex.running_model.as_deref(), Some("next-model"));
}

/// Codex reads no effort as the one the thread has, which belongs to the
/// earlier model.
#[test]
fn a_model_picked_during_a_goal_without_an_effort_takes_its_default() {
    let mut codex = with_goal("active");
    codex
        .default_reasoning
        .insert("next-model".into(), "high".into());
    let picked = codex
        .command(Command::SetModel {
            model: "next-model".into(),
            reasoning: None,
        })
        .unwrap();
    assert_eq!(thread_settings(&picked), [only_model("next-model")]);
}

#[test]
fn a_model_picked_with_no_goal_under_way_waits_for_the_next_message() {
    for ended in [
        updated("Fix the build", "paused"),
        updated("Fix the build", "blocked"),
        updated("Fix the build", "complete"),
        json!({"method":"thread/goal/cleared","params":{"threadId":"thread-exact"}}),
    ] {
        let mut codex = with_goal("active");
        codex.receive(ended.clone()).unwrap();
        let picked = pick(&mut codex, "next-model");
        assert!(picked.writes.is_empty(), "{ended}");
        assert_eq!(status_text(&picked), Some(WAITS));
        assert_eq!(sent_model(&mut codex), "next-model");
    }
}

#[test]
fn a_refused_model_leaves_the_goal_its_earlier_one_and_keeps_the_choice() {
    for paused in [false, true] {
        let mut codex = with_goal("active");
        let picked = pick(&mut codex, "next-model");
        if paused {
            codex.receive(updated("Fix the build", "paused")).unwrap();
        }
        let refused = codex
            .receive(settings_answer(&picked, Some("the disk is full")))
            .unwrap();
        assert!(refused.writes.is_empty());
        assert_eq!(status_text(&refused), Some(WAITS));
        let told = "The goal's next turns keep the earlier model and effort. Your choice waits for the next turn you start. Codex didn't take it for the goal: the disk is full";
        // A paused goal has no next turns to warn of.
        assert_eq!(
            errors(&refused),
            if paused { vec![] } else { vec![told] },
            "paused: {paused}"
        );
        assert_eq!(codex.selected.as_deref(), Some("next-model"));
        codex
            .receive(turn("turn/started", "one", "inProgress"))
            .unwrap();
        assert_eq!(codex.running_model.as_deref(), Some("model"));
        codex
            .receive(turn("turn/completed", "one", "completed"))
            .unwrap();
        assert_eq!(sent_model(&mut codex), "next-model");
    }
}

#[test]
fn the_last_of_two_quick_picks_counts() {
    let refusal = Some("the disk is full");
    // What Codex answers to each, and the model the goal's next turn has.
    for (first, last, model) in [
        (None, None, "last-model"),
        (refusal, None, "last-model"),
        (None, refusal, "next-model"),
        (refusal, refusal, "model"),
    ] {
        let mut codex = with_goal("active");
        let picks = ["next-model", "last-model"].map(|id| pick(&mut codex, id));
        assert_eq!(thread_settings(&picks[1]), [only_model("last-model")]);
        for ((picked, id), refused) in picks
            .iter()
            .zip(["next-model", "last-model"])
            .zip([first, last])
        {
            let answered = codex.receive(settings_answer(picked, refused)).unwrap();
            // Only the last pick's refusal is worth telling.
            let told = usize::from(refused.is_some() && id == "last-model");
            assert_eq!(errors(&answered).len(), told, "{id} {refused:?}");
            if refused.is_none() {
                codex.receive(settings_updated(id)).unwrap();
            }
        }
        codex
            .receive(turn("turn/started", "one", "inProgress"))
            .unwrap();
        assert_eq!(codex.running_model.as_deref(), Some(model));
        assert_eq!(codex.selected.as_deref(), Some("last-model"));
    }
}

#[test]
fn a_pick_that_crosses_a_pause_goes_with_the_resumed_goal() {
    let mut codex = with_goal("active");
    codex.interrupt_by_reader().unwrap();
    let crossing = pick(&mut codex, "next-model");
    assert_eq!(thread_settings(&crossing), [only_model("next-model")]);
    codex.receive(updated("Fix the build", "paused")).unwrap();
    assert!(pick(&mut codex, "last-model").writes.is_empty());
    let resumed = slash(&mut codex, "/goal resume").unwrap();
    assert_eq!(methods(&resumed), ["thread/settings/update"]);
    assert_eq!(thread_settings(&resumed), [only_model("last-model")]);
}

/// The goal is sent once the first pick is set, so a second one has to reach
/// Codex before that.
#[test]
fn a_pick_while_the_goals_model_is_set_replaces_it() {
    let mut codex = with_goal("paused");
    pick(&mut codex, "next-model");
    let asked = slash(&mut codex, "/goal resume").unwrap();
    let picked = pick(&mut codex, "last-model");
    assert_eq!(thread_settings(&picked), [only_model("last-model")]);
    let answered = codex.receive(settings_answer(&asked, None)).unwrap();
    assert_eq!(methods(&answered), ["thread/goal/set"]);

    // A stop keeps the goal back, so there are no turns to change.
    let mut codex = with_goal("paused");
    pick(&mut codex, "next-model");
    slash(&mut codex, "/goal resume").unwrap();
    codex.interrupt_by_reader().unwrap();
    assert!(pick(&mut codex, "last-model").writes.is_empty());
}

#[test]
fn a_closes_interrupt_is_over_when_its_own_turn_ends() {
    let mut codex = adapter();
    for frame in [
        updated("Fix the build", "active"),
        turn("turn/started", "one", "inProgress"),
    ] {
        codex.receive(frame).unwrap();
    }
    assert!(!codex.interrupted_turn_ended());
    codex.command(Command::Interrupt).unwrap();
    assert!(!codex.interrupted_turn_ended());
    for frame in [
        turn("turn/completed", "one", "interrupted"),
        turn("turn/started", "two", "inProgress"),
    ] {
        codex.receive(frame).unwrap();
        assert!(codex.interrupted_turn_ended());
    }
    assert!(codex.activity.is_busy());
    // Another interrupt is for the turn that runs now.
    codex.command(Command::Interrupt).unwrap();
    assert!(!codex.interrupted_turn_ended());
}

/// A close waits for the goal's next turn only once the stop interrupts it.
#[test]
fn a_goals_next_turn_holds_a_close_once_it_is_interrupted() {
    let mut codex = adapter();
    for frame in [
        updated("Fix the build", "active"),
        turn("turn/started", "one", "inProgress"),
    ] {
        codex.receive(frame).unwrap();
    }
    let stop = codex.interrupt_by_reader().unwrap();
    for frame in [
        turn("turn/completed", "one", "interrupted"),
        turn("turn/started", "two", "inProgress"),
        json!({"id":stop.writes[0]["id"],
            "result":{"goal":goal_of("Fix the build", "paused")}}),
    ] {
        codex.receive(frame).unwrap();
        assert!(codex.interrupted_turn_ended());
    }
    let shown = codex.receive(works("two")).unwrap();
    assert_eq!(methods(&shown), ["turn/interrupt"]);
    assert!(!codex.interrupted_turn_ended());
    codex
        .receive(turn("turn/completed", "two", "interrupted"))
        .unwrap();
    assert!(codex.interrupted_turn_ended());
}

#[test]
fn a_goals_next_turn_is_due_for_a_moment_after_the_last() {
    let mut codex = adapter();
    codex.receive(updated("Fix the build", "active")).unwrap();
    assert!(codex.next_turn_due(), "the goal was just set");
    codex
        .receive(turn("turn/started", "one", "inProgress"))
        .unwrap();
    assert!(!codex.next_turn_due(), "it is under way");
    codex
        .receive(turn("turn/completed", "one", "completed"))
        .unwrap();
    assert!(codex.next_turn_due());
    // What Codex counts meanwhile makes the wait no longer.
    let ended = codex.goals.next_turn_from;
    codex.receive(updated("Fix the build", "active")).unwrap();
    assert_eq!(codex.goals.next_turn_from, ended);
    codex.goals.next_turn_from = Instant::now().checked_sub(NEXT_TURN_WAIT);
    assert!(!codex.next_turn_due(), "Codex never went on");

    for status in ["paused", "usageLimited", "complete"] {
        codex.receive(updated("Fix the build", status)).unwrap();
        assert!(!codex.next_turn_due(), "{status}");
    }
}

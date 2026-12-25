//! Choosing bypassPermissions in a chat whose process was launched in
//! another mode: the conversation goes on in a new process, at rest.

use super::send_now_tests::{queue, working};
use super::*;
use crate::chat::protocol::ProviderRestart;
use crate::model::LaunchRecipe;

const SESSION: &str = "00000000-0000-4000-8000-000000000001";

/// A conversation at work in a process launched to resume it, asking.
fn asking() -> Claude {
    let mut adapter = working();
    adapter.session_id = Some(SESSION.into());
    adapter.resumed = true;
    adapter.prepared_identity = Some(PreparedIdentity {
        session_id: SESSION.into(),
        resumed: true,
        settings: ResumeSettings::default(),
        limits: serde_json::Map::new(),
    });
    adapter.reported_permission_mode = Some("manual".into());
    adapter
}

fn at_rest() -> Claude {
    let mut adapter = asking();
    end_turn(&mut adapter);
    assert!(!adapter.activity.is_busy());
    adapter
}

fn choose(adapter: &mut dyn Adapter, mode: &str) -> Step {
    adapter
        .command(Command::SetPermissionMode { mode: mode.into() })
        .unwrap()
}

fn answer(adapter: &mut dyn Adapter, request: &Value, response: Value) -> Step {
    adapter
        .receive(json!({"type":"control_response","response":{
            "subtype":"success","request_id":request["request_id"],"response":response}}))
        .unwrap()
}

fn refuse(adapter: &mut dyn Adapter, request: &Value, code: &str, error: &str) -> Step {
    adapter
        .receive(json!({"type":"control_response","response":{
            "subtype":"error","request_id":request["request_id"],"error":error,"error_code":code}}))
        .unwrap()
}

/// Claude Code refuses the mode because of how its process was launched.
fn refuse_unlaunched(adapter: &mut dyn Adapter, request: &Value) -> Step {
    refuse(
        adapter,
        request,
        "bypass_not_launched",
        "Cannot set permission mode to bypassPermissions because the session was not launched with --dangerously-skip-permissions",
    )
}

/// The person chooses the mode and this process refuses it.
fn choose_bypass(adapter: &mut Claude) -> Step {
    let request = choose(adapter, BYPASS);
    refuse_unlaunched(adapter, &request.writes[0])
}

fn end_turn(adapter: &mut Claude) -> Step {
    adapter
        .receive(json!({"type":"result","subtype":"success","is_error":false}))
        .unwrap()
}

/// Claude Code lets go of a queued message, answering whoever asked for it.
fn cancelled(adapter: &mut Claude, id: &str) -> Step {
    let asked = adapter
        .controls
        .iter()
        .find(|(_, request)| request["message_uuid"] == id)
        .map(|(request, _)| json!({"request_id":request}));
    if let Some(asked) = asked {
        answer(adapter, &asked, json!({"cancelled":true}));
    }
    adapter
        .receive(json!({"type":"command_lifecycle","command_uuid":id,"state":"cancelled"}))
        .unwrap()
}

fn background(adapter: &mut Claude, tasks: Value) -> Step {
    adapter
        .receive(
            json!({"type":"system","subtype":"background_tasks_changed","uuid":"l","tasks":tasks}),
        )
        .unwrap()
}

fn restarted(adapter: &mut Claude) -> ProviderRestart {
    adapter
        .take_restart()
        .expect("the conversation is at rest")
        .unwrap()
}

/// Answers what the new process is asked until it takes input, reporting
/// that it was launched in the mode, and returns its last answer's step.
fn open(restart: &mut ProviderRestart) -> Step {
    let start = restart.initial.writes[0].clone();
    assert_eq!(start["request"]["subtype"], "initialize");
    let mut step = answer(
        restart.adapter.as_mut(),
        &start,
        json!({"claude_code_version":"2.1.325","current_permission_mode":BYPASS}),
    );
    while restart.adapter.initialization_pending() {
        let next = step.writes[0].clone();
        step = answer(restart.adapter.as_mut(), &next, json!({}));
    }
    step
}

fn modes(step: &Step) -> Vec<&str> {
    step.events
        .iter()
        .filter_map(|event| match event {
            Event::PermissionMode(mode) => mode.as_deref(),
            _ => None,
        })
        .collect()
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

fn status(step: &Step) -> Option<&str> {
    step.events.iter().rev().find_map(|event| match event {
        Event::Status { detail, .. } => Some(detail.as_str()),
        _ => None,
    })
}

fn notices(step: &Step) -> Vec<&str> {
    step.events
        .iter()
        .filter_map(|event| match event {
            Event::Item(Item {
                content:
                    ItemContent::Delivery {
                        kind: DeliveryKind::Notice,
                        summary,
                        ..
                    },
                ..
            }) => Some(summary.as_str()),
            _ => None,
        })
        .collect()
}

fn notice_bodies(events: &[Event]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Item(Item {
                content:
                    ItemContent::Delivery {
                        kind: DeliveryKind::Notice,
                        body,
                        ..
                    },
                ..
            }) => Some(body.as_str()),
            _ => None,
        })
        .collect()
}

/// The subtype of each control request in `step`, or the text of the message.
fn written(step: &Step) -> Vec<&str> {
    step.writes
        .iter()
        .map(|write| match string(write, "type") {
            "user" => string(&write["message"]["content"][0], "text"),
            _ => string(&write["request"], "subtype"),
        })
        .collect()
}

fn reopens_in(adapter: &dyn Adapter) -> Option<String> {
    adapter
        .stopped_continuity()
        .claude_settings()
        .and_then(|settings| settings.permission_mode)
}

#[test]
fn an_idle_chat_goes_on_in_a_process_launched_for_the_mode() {
    let mut adapter = at_rest();
    adapter.selected = Some("opus".into());
    adapter.settings.model = Some("opus".into());
    let request = choose(&mut adapter, BYPASS);
    assert_eq!(
        request.writes[0]["request"],
        json!({"subtype":"set_permission_mode","mode":BYPASS}),
        "Claude Code is told nothing it doesn't know"
    );
    assert!(adapter.take_restart().is_none(), "it may yet accept");
    let refused = refuse_unlaunched(&mut adapter, &request.writes[0]);
    assert!(errors(&refused).is_empty(), "{:?}", refused.events);
    assert!(modes(&refused).is_empty());
    assert!(adapter.mode_pending());

    let mut restart = restarted(&mut adapter);
    let mut arguments = ["--model", "opus", "--permission-mode", "default"]
        .map(str::to_owned)
        .to_vec();
    let resume = format!("--resume={SESSION}");
    arguments.push(resume.clone());
    restart.apply(&mut arguments).unwrap();
    assert_eq!(
        arguments,
        [
            "--model",
            "opus",
            "--permission-mode",
            "default",
            resume.as_str(),
            "--permission-mode",
            BYPASS,
        ],
        "Claude Code takes the last mode it is given"
    );
    assert!(matches!(
        restart.initial.events.first(),
        Some(Event::Ready(false))
    ));
    assert!(modes(&restart.initial).is_empty());
    assert_eq!(
        reopens_in(restart.adapter.as_ref()).as_deref(),
        Some("manual"),
        "a process that dies before it confirms the mode leaves the last one"
    );

    let start = restart.initial.writes[0].clone();
    let started = answer(
        restart.adapter.as_mut(),
        &start,
        json!({"claude_code_version":"2.1.325","current_permission_mode":BYPASS}),
    );
    assert_eq!(modes(&started), [BYPASS], "the new process says so itself");
    assert_eq!(started.writes[0]["request"]["model"], "opus");
    let model = answer(restart.adapter.as_mut(), &started.writes[0], json!({}));
    let mode = model
        .writes
        .iter()
        .find(|write| write["request"]["subtype"] == "set_permission_mode")
        .unwrap();
    assert_eq!(mode["request"]["mode"], BYPASS);
    let ready = answer(restart.adapter.as_mut(), mode, json!({}));
    assert!(
        ready
            .events
            .iter()
            .any(|event| matches!(event, Event::Ready(true)))
    );
    assert_eq!(
        reopens_in(restart.adapter.as_ref()).as_deref(),
        Some(BYPASS)
    );

    // This process takes every mode by request.
    for mode in ["plan", BYPASS] {
        let request = choose(restart.adapter.as_mut(), mode);
        let taken = answer(restart.adapter.as_mut(), &request.writes[0], json!({}));
        assert_eq!(modes(&taken), [mode]);
        assert!(restart.adapter.take_restart().is_none());
    }
}

/// Claude Code saves nothing before the first prompt, and would refuse to
/// resume a conversation it never saved.
#[test]
fn a_chat_without_a_prompt_keeps_its_session_id() {
    let root = tempfile::tempdir().unwrap();
    let mut adapter = at_rest();
    adapter.resumed = false;
    adapter.prepared_identity.as_mut().unwrap().resumed = false;
    adapter.transcripts = Some((root.path().join("config"), root.path().to_path_buf()));
    choose_bypass(&mut adapter);
    let restart = restarted(&mut adapter);
    let option = format!("--session-id={SESSION}");
    assert_eq!(restart.remove, [option.as_str()]);
    assert_eq!(restart.add, [option.as_str(), "--permission-mode", BYPASS]);
}

#[test]
fn a_turn_holds_the_switch_and_the_queue_goes_to_the_new_process() {
    let mut adapter = asking();
    let first = queue(&mut adapter, "first", PromptMode::Queue, true);
    let steer = queue(&mut adapter, "steer", PromptMode::Steer, true);
    let refused = choose_bypass(&mut adapter);
    assert_eq!(
        status(&refused),
        Some("Claude switches to YOLO when this turn ends")
    );
    assert_eq!(
        written(&refused),
        ["cancel_async_message"],
        "what is steered into the turn stays in it"
    );
    assert_eq!(refused.writes[0]["request"]["message_uuid"], first.as_str());
    cancelled(&mut adapter, &first);
    let second = adapter
        .command(Command::Prompt {
            text: "second".into(),
            attachments: Vec::new(),
            mode: PromptMode::Queue,
        })
        .unwrap();
    assert_eq!(written(&second), ["second", "cancel_async_message"]);
    let id = string(&second.writes[0], "uuid").to_owned();
    cancelled(&mut adapter, &id);
    assert!(
        !adapter.capabilities().queue_holds,
        "it doesn't wait for the reader"
    );
    assert!(adapter.take_restart().is_none());
    for state in ["started", "completed"] {
        adapter
            .receive(json!({"type":"command_lifecycle","command_uuid":steer,"state":state}))
            .unwrap();
    }
    let ended = end_turn(&mut adapter);
    assert!(ended.writes.is_empty(), "{:?}", ended.writes);

    let mut restart = restarted(&mut adapter);
    let kept: Vec<_> = restart
        .adapter
        .recovery_queue()
        .unwrap()
        .into_iter()
        .map(|message| message.text)
        .collect();
    assert_eq!(kept, ["first", "second"], "even if the process won't start");
    let ready = open(&mut restart);
    assert_eq!(written(&ready), ["first", "second"]);
}

/// A Send now that Claude Code left unanswered may still act on the queue, so
/// that stays, and holds the switch no longer than the queue does.
#[test]
fn a_send_now_left_unanswered_does_not_hold_the_switch() {
    let mut adapter = asking();
    let first = queue(&mut adapter, "first", PromptMode::Queue, true);
    adapter.command(Command::SendQueuedNow).unwrap();
    let deadline = adapter.outcome_deadline().unwrap();
    adapter.expire_outcome(deadline).unwrap();
    let refused = choose_bypass(&mut adapter);
    assert!(refused.writes.is_empty(), "{:?}", refused.writes);
    assert!(adapter.take_restart().is_none());
    for state in ["started", "completed"] {
        adapter
            .receive(json!({"type":"command_lifecycle","command_uuid":first,"state":state}))
            .unwrap();
    }
    end_turn(&mut adapter);
    assert!(
        adapter
            .controls
            .values()
            .any(|request| request["send_now"] == true)
    );
    let restart = restarted(&mut adapter);
    assert!(restart.adapter.recovery_queue().unwrap().is_empty());
}

#[test]
fn a_restart_leaves_a_queue_the_reader_stopped_to_them() {
    let mut adapter = asking();
    let first = queue(&mut adapter, "first", PromptMode::Queue, true);
    choose_bypass(&mut adapter);
    cancelled(&mut adapter, &first);
    adapter.interrupt_by_reader().unwrap();
    assert!(adapter.capabilities().queue_holds);
    let stop = adapter
        .controls
        .iter()
        .find(|(_, request)| request["subtype"] == "interrupt")
        .map(|(id, _)| json!({"request_id":id}))
        .unwrap();
    answer(&mut adapter, &stop, json!({"still_queued":[]}));
    end_turn(&mut adapter);
    let mut restart = restarted(&mut adapter);
    let ready = open(&mut restart);
    assert!(ready.writes.is_empty(), "{:?}", ready.writes);
    let sent = restart.adapter.command(Command::SendQueuedNow).unwrap();
    assert_eq!(written(&sent), ["first"]);
}

#[test]
fn background_work_holds_the_switch_until_claude_has_answered_for_it() {
    let mut adapter = asking();
    let shell = json!([{"task_id":"b1","task_type":"local_bash","description":"Dev server"}]);
    background(&mut adapter, shell);
    choose_bypass(&mut adapter);
    // That may be long in ending, so this process takes the queue as ever.
    let queued = adapter
        .command(Command::Prompt {
            text: "meanwhile".into(),
            attachments: Vec::new(),
            mode: PromptMode::Queue,
        })
        .unwrap();
    assert_eq!(written(&queued), ["meanwhile"]);
    let id = string(&queued.writes[0], "uuid").to_owned();
    for state in ["started", "completed"] {
        adapter
            .receive(json!({"type":"command_lifecycle","command_uuid":id,"state":state}))
            .unwrap();
    }
    let ended = end_turn(&mut adapter);
    let waits = "Claude switches to YOLO when its background work ends";
    assert_eq!(status(&ended), Some(waits));
    assert_eq!(notices(&ended), [waits]);
    assert!(
        notice_bodies(&ended.events)[0].contains("Still running: Dev server."),
        "{:?}",
        ended.events
    );
    assert_eq!(
        adapter.mode_wait().as_deref(),
        Some(
            "Claude switches to YOLO when its background work ends. Ask Claude to stop that work or choose another mode"
        )
    );
    assert!(adapter.take_restart().is_none());

    // The one notice keeps to what runs.
    let more = background(
        &mut adapter,
        json!([
            {"task_id":"b1","task_type":"local_bash","description":"Dev server"},
            {"task_id":"b2","task_type":"local_bash","description":"Test run"},
        ]),
    );
    assert!(notice_bodies(&more.events)[0].contains("Still running: Dev server and Test run."));
    assert_eq!(notices(&more), [waits]);

    // As it does when Claude stops some of it, asked to, in a turn.
    adapter.activity.set_reserved(true);
    let shell = json!([{"task_id":"b1","task_type":"local_bash","description":"Dev server"}]);
    let during = background(&mut adapter, shell);
    assert!(notices(&during).is_empty(), "the turn holds the switch now");
    let ended = end_turn(&mut adapter);
    assert!(notice_bodies(&ended.events)[0].contains("Still running: Dev server."));
    assert!(adapter.take_restart().is_none());

    background(&mut adapter, json!([]));
    assert!(
        adapter.take_restart().is_none(),
        "Claude Code may start a turn on the work's report"
    );
    let due = adapter.outcome_deadline().unwrap();
    assert!(adapter.expire_outcome(due).is_none());
    assert!(adapter.mode_wait().is_none());
    let restart = restarted(&mut adapter);
    assert!(
        restart
            .initial
            .events
            .iter()
            .any(|event| matches!(event, Event::ItemsRemoved { ids } if ids.len() == 1))
    );
}

/// Claude Code marks a task that only watches as ambient. The conversation
/// lists none of those, so one can't hold a switch nobody could free.
#[test]
fn a_task_that_only_watches_does_not_hold_the_switch() {
    let watch =
        json!({"task_id":"m1","task_type":"local_bash","description":"Watch","ambient":true});
    let mut adapter = asking();
    background(&mut adapter, json!([watch]));
    choose_bypass(&mut adapter);
    let ended = end_turn(&mut adapter);
    assert!(notices(&ended).is_empty(), "{:?}", ended.events);
    assert!(adapter.mode_wait().is_none());
    // It ends with the process, which the person hears as nobody asked them.
    let restart = restarted(&mut adapter);
    assert_eq!(
        notices(&restart.initial),
        ["The switch to YOLO ended something Claude was watching"]
    );
    assert!(
        notice_bodies(&restart.initial.events)[0].contains("Ask Claude to watch it again"),
        "{:?}",
        restart.initial.events
    );

    // Nor does it once the work beside it has ended.
    let mut adapter = asking();
    background(
        &mut adapter,
        json!([watch, {"task_id":"b1","task_type":"local_bash","description":"Dev server"}]),
    );
    choose_bypass(&mut adapter);
    end_turn(&mut adapter);
    background(&mut adapter, json!([watch]));
    assert!(
        adapter.take_restart().is_none(),
        "its report may start a turn"
    );
    let due = adapter.outcome_deadline().unwrap();
    assert!(adapter.expire_outcome(due).is_none());
    restarted(&mut adapter);
}

/// Approving a plan names the mode the conversation goes on in, as choosing
/// it in the picker does.
#[test]
fn approving_a_plan_in_an_asking_mode_withdraws_the_switch() {
    let plan = || {
        json!({"type":"control_request","request_id":"plan","request":{
            "subtype":"can_use_tool","tool_name":"ExitPlanMode","tool_use_id":"plan-call",
            "requires_user_interaction":true,"input":{"plan":"Plan"}}})
    };
    for approval in ["approve:manual", "approve:acceptEdits"] {
        // After Claude Code refused the mode.
        let mut adapter = asking();
        let first = queue(&mut adapter, "first", PromptMode::Queue, true);
        choose_bypass(&mut adapter);
        cancelled(&mut adapter, &first);
        adapter.receive(plan()).unwrap();
        let approved = adapter
            .answer("plan".into(), approval.into(), vec![])
            .unwrap();
        assert!(!adapter.mode_pending(), "{approval}");
        assert!(
            written(&approved).contains(&"first"),
            "{approval}: the queue waits for the new process no more"
        );
        end_turn(&mut adapter);
        assert!(adapter.take_restart().is_none(), "{approval}");

        // And before it does.
        let mut adapter = asking();
        let bypass = choose(&mut adapter, BYPASS);
        adapter.receive(plan()).unwrap();
        adapter
            .answer("plan".into(), approval.into(), vec![])
            .unwrap();
        let refused = refuse_unlaunched(&mut adapter, &bypass.writes[0]);
        assert!(errors(&refused).is_empty(), "{approval}");
        assert!(!adapter.mode_pending(), "{approval}");
        end_turn(&mut adapter);
        assert!(adapter.take_restart().is_none(), "{approval}");
    }
}

/// So does keeping it in planning, which says Claude stays in that mode.
#[test]
fn keeping_a_plan_in_planning_withdraws_the_switch() {
    let mut adapter = asking();
    let first = queue(&mut adapter, "first", PromptMode::Queue, true);
    choose_bypass(&mut adapter);
    cancelled(&mut adapter, &first);
    adapter
        .receive(
            json!({"type":"control_request","request_id":"plan","request":{
            "subtype":"can_use_tool","tool_name":"ExitPlanMode","tool_use_id":"plan-call",
            "requires_user_interaction":true,"input":{"plan":"Plan"}}}),
        )
        .unwrap();
    let kept = adapter
        .answer("plan".into(), chat::DENY.into(), vec![])
        .unwrap();
    assert!(!adapter.mode_pending());
    assert!(modes(&kept).is_empty(), "{:?}", kept.events);
    assert!(
        written(&kept).contains(&"first"),
        "the queue waits for the new process no more"
    );
    end_turn(&mut adapter);
    assert!(adapter.take_restart().is_none());
}

/// The bypass a new process is still to be asked for must not go out after a
/// mode the person chose meanwhile, nor what they queued before Claude has
/// answered for that mode.
#[test]
fn a_mode_chosen_while_the_new_process_starts_is_the_one_it_runs_in() {
    let starting = || {
        let mut adapter = asking();
        adapter.settings.model = Some("opus".into());
        let first = queue(&mut adapter, "first", PromptMode::Queue, true);
        choose_bypass(&mut adapter);
        cancelled(&mut adapter, &first);
        end_turn(&mut adapter);
        restarted(&mut adapter)
    };
    let launched = json!({"claude_code_version":"2.1.325","current_permission_mode":BYPASS});
    // Before the process has answered at all, or between two settings.
    for early in [true, false] {
        for refused in [false, true] {
            let mut restart = starting();
            let start = restart.initial.writes[0].clone();
            let adapter = restart.adapter.as_mut();
            let chosen = early.then(|| choose(adapter, "auto"));
            let started = answer(adapter, &start, launched.clone());
            assert_eq!(written(&started), ["set_model"]);
            let chosen = chosen.unwrap_or_else(|| choose(adapter, "auto")).writes[0].clone();
            assert_eq!(chosen["request"]["mode"], "auto");
            let model = answer(adapter, &started.writes[0], json!({}));
            assert!(model.writes.is_empty(), "{early}: {:?}", model.writes);
            assert!(adapter.initialization_pending());

            let answered = if refused {
                let refused = refuse(adapter, &chosen, "auto_unavailable", "Not on this plan");
                assert_eq!(errors(&refused).len(), 1);
                assert_eq!(written(&refused), ["set_permission_mode"]);
                assert_eq!(
                    refused.writes[0]["request"]["mode"], "manual",
                    "rather than the one the process was launched in"
                );
                assert!(adapter.initialization_pending());
                answer(adapter, &refused.writes[0], json!({}))
            } else {
                answer(adapter, &chosen, json!({}))
            };
            let mode = if refused { "manual" } else { "auto" };
            assert_eq!(modes(&answered), [mode]);
            assert_eq!(written(&answered), ["first"]);
            assert!(!adapter.initialization_pending());
            assert_eq!(reopens_in(adapter).as_deref(), Some(mode));
        }
    }

    // One already on its way is followed by the person's, also when Claude
    // Code refuses it.
    for refused in [false, true] {
        let mut restart = starting();
        let start = restart.initial.writes[0].clone();
        let adapter = restart.adapter.as_mut();
        let started = answer(adapter, &start, launched.clone());
        let bypass = answer(adapter, &started.writes[0], json!({}));
        assert_eq!(bypass.writes[0]["request"]["mode"], BYPASS);
        let plan = choose(adapter, "plan");
        let answered = if refused {
            refuse(adapter, &bypass.writes[0], "bypass_disabled", "Disabled")
        } else {
            answer(adapter, &bypass.writes[0], json!({}))
        };
        assert!(answered.writes.is_empty(), "{:?}", answered.writes);
        assert!(adapter.initialization_pending());
        assert!(adapter.command(deny_rule()).is_err(), "still starting");
        let taken = answer(adapter, &plan.writes[0], json!({}));
        assert_eq!(modes(&taken), ["plan"]);
        assert_eq!(written(&taken), ["first"]);
    }
}

fn deny_rule() -> Command {
    Command::UpdatePermissionSettings {
        update: chat::PermissionSettingsUpdate::AddRule {
            behavior: chat::PermissionBehavior::Deny,
            rule: "Read(.env)".into(),
        },
    }
}

fn reported_settings() -> super::super::claude_permissions::Snapshot {
    super::super::claude_permissions::Snapshot::parse(&json!({"effective":{},"sources":[]}))
        .unwrap()
}

/// The settings the new process is still to be given would replace the rule.
#[test]
fn a_rule_cannot_be_changed_while_the_new_process_starts() {
    let mut adapter = at_rest();
    adapter.permissions = Some(reported_settings());
    choose_bypass(&mut adapter);
    let mut restart = restarted(&mut adapter);
    assert_eq!(
        restart.adapter.command(deny_rule()).unwrap_err(),
        "Claude is still starting, so the permission settings weren't changed. Make the change again once it's ready."
    );
    // Nor is it attached to a read made meanwhile.
    restart
        .adapter
        .command(Command::RefreshPermissions)
        .unwrap();
    assert!(restart.adapter.command(deny_rule()).is_err());
    open(&mut restart);
    restart.adapter.command(deny_rule()).unwrap();
}

/// The new process would run actions unasked without the rule.
#[test]
fn a_rule_claude_does_not_confirm_withdraws_the_switch() {
    let withdrawn = |adapter: &mut Claude, step: &Step| {
        assert_eq!(notices(step), ["Claude did not switch to YOLO"]);
        assert_eq!(errors(step).len(), 1);
        assert!(!adapter.mode_pending());
        assert!(adapter.take_restart().is_none());
    };
    let past = || Some(Instant::now() - PERMISSION_READ_GRACE - Duration::from_millis(1));

    // Attached to a read, it gets its own time.
    let mut adapter = at_rest();
    adapter.command(Command::RefreshPermissions).unwrap();
    let read = Instant::now() - PERMISSION_READ_GRACE / 2;
    adapter.permissions_asked = Some(read);
    assert!(adapter.command(deny_rule()).unwrap().writes.is_empty());
    assert!(adapter.permissions_asked.unwrap() > read);
    choose_bypass(&mut adapter);
    assert!(adapter.take_restart().is_none());
    adapter.permissions_asked = past();
    assert!(
        adapter.take_restart().is_none(),
        "its time is over, but nobody has been told"
    );
    let now = Instant::now();
    assert!(adapter.outcome_deadline().unwrap() <= now);
    let step = adapter.expire_outcome(now).unwrap();
    withdrawn(&mut adapter, &step);
    assert!(adapter.expire_outcome(now).is_none());

    // Looking at the settings again gives up on it as well.
    let mut adapter = at_rest();
    adapter.permissions = Some(reported_settings());
    adapter.command(deny_rule()).unwrap();
    choose_bypass(&mut adapter);
    adapter.permissions_asked = past();
    let step = adapter.command(Command::RefreshPermissions).unwrap();
    withdrawn(&mut adapter, &step);

    // A refusal leaves the process without the rule too.
    let mut adapter = at_rest();
    adapter.permissions = Some(reported_settings());
    let change = adapter.command(deny_rule()).unwrap();
    choose_bypass(&mut adapter);
    let step = refuse(&mut adapter, &change.writes[0], "policy", "Not allowed");
    withdrawn(&mut adapter, &step);
}

/// Claude may have made a change it never confirmed. The new process is given
/// it once a read shows it, and isn't started while nobody knows.
#[test]
fn a_change_left_unconfirmed_is_read_before_the_switch() {
    let unconfirmed = || {
        let mut adapter = at_rest();
        adapter.permissions = Some(reported_settings());
        adapter.command(deny_rule()).unwrap();
        adapter.retire_permission_requests(&mut Step::default());
        assert_eq!(adapter.unconfirmed_permissions.len(), 1);
        adapter
    };

    let mut adapter = unconfirmed();
    let refused = choose_bypass(&mut adapter);
    assert_eq!(written(&refused), ["get_settings"]);
    assert!(adapter.take_restart().is_none());
    let rules = json!({"deny":["Read(.env)"]});
    answer(
        &mut adapter,
        &refused.writes[0],
        json!({"effective":{},"sources":[
            {"source":"flagSettings","settings":{"permissions":rules}}
        ]}),
    );
    let restart = restarted(&mut adapter);
    let kept = restart
        .adapter
        .stopped_continuity()
        .claude_settings()
        .unwrap();
    assert_eq!(kept.flags["permissions"]["deny"], json!(["Read(.env)"]));

    // A read that fails or goes unanswered leaves it unknown.
    let mut adapter = unconfirmed();
    let refused = choose_bypass(&mut adapter);
    let step = refuse(&mut adapter, &refused.writes[0], "busy", "Try again");
    assert_eq!(notices(&step), ["Claude did not switch to YOLO"]);
    assert!(!adapter.mode_pending());

    let mut adapter = unconfirmed();
    choose_bypass(&mut adapter);
    adapter.permissions_asked =
        Some(Instant::now() - PERMISSION_READ_GRACE - Duration::from_millis(1));
    assert!(adapter.take_restart().is_none());
    let step = adapter.expire_outcome(Instant::now()).unwrap();
    assert_eq!(notices(&step), ["Claude did not switch to YOLO"]);
    assert!(!adapter.mode_pending());
}

/// The new process is kept to what a project that is off forbids, which still
/// isn't saved as the chat's own.
#[test]
fn a_project_that_is_off_limits_the_new_process_too() {
    let mut adapter = at_rest();
    let limits = json!({"permissions":{"deny":["Bash(curl:*)"]}});
    adapter.restrict(limits.as_object().unwrap());
    adapter.settings.flags = json!({"permissions":{"deny":["Bash(rm:*)","Bash(curl:*)"]}})
        .as_object()
        .unwrap()
        .clone();
    choose_bypass(&mut adapter);
    let mut restart = restarted(&mut adapter);
    let own = json!({"permissions":{"deny":["Bash(rm:*)"]}});
    let kept = |restart: &ProviderRestart| {
        let settings = restart.adapter.stopped_continuity().claude_settings();
        Value::Object(settings.unwrap().flags)
    };
    assert_eq!(kept(&restart), own);

    let start = restart.initial.writes[0].clone();
    let step = answer(
        restart.adapter.as_mut(),
        &start,
        json!({"claude_code_version":"2.1.325","current_permission_mode":BYPASS}),
    );
    assert_eq!(written(&step), ["apply_flag_settings"]);
    assert_eq!(
        step.writes[0]["request"]["settings"],
        json!({"permissions":{"deny":["Bash(rm:*)","Bash(curl:*)"]}})
    );
    let mode = answer(restart.adapter.as_mut(), &step.writes[0], json!({}));
    assert_eq!(written(&mode), ["set_permission_mode"]);
    answer(restart.adapter.as_mut(), &mode.writes[0], json!({}));
    assert!(!restart.adapter.initialization_pending());
    assert_eq!(kept(&restart), own);
}

/// An answer that never comes holds the switch no longer than the next
/// request of its kind would wait for it.
#[test]
fn a_lost_answer_that_changes_nothing_does_not_hold_the_switch() {
    let mut adapter = at_rest();
    choose_bypass(&mut adapter);
    adapter
        .control(json!({"subtype":"get_context_usage"}))
        .unwrap();
    adapter
        .ask_permissions(json!({"subtype":"get_settings"}))
        .unwrap();
    assert!(adapter.take_restart().is_none());
    let wait = adapter.outcome_deadline().unwrap() - Instant::now();
    assert!(wait <= PERMISSION_READ_GRACE);

    adapter.permissions_asked =
        Some(Instant::now() - PERMISSION_READ_GRACE - Duration::from_millis(1));
    assert!(
        adapter.restart_deadline().is_none(),
        "a time gone by wakes nobody again"
    );
    let restart = restarted(&mut adapter);
    assert_eq!(written(&restart.initial), ["initialize"]);

    // One that has no such bound still holds it.
    let mut adapter = at_rest();
    choose_bypass(&mut adapter);
    adapter
        .control(json!({"subtype":"set_model","model":"opus"}))
        .unwrap();
    assert!(adapter.take_restart().is_none());
}

#[test]
fn a_restart_says_once_what_ended_with_the_process() {
    let mut adapter = asking();
    choose_bypass(&mut adapter);
    end_turn(&mut adapter);
    let restart = restarted(&mut adapter);
    assert!(notices(&restart.initial).is_empty(), "nothing was lost");

    let mut adapter = asking();
    adapter.commands = vec![SlashCommand {
        name: "add-dir".into(),
        description: "Add a folder".into(),
    }];
    adapter
        .receive(
            json!({"type":"control_request","request_id":"command","request":{
            "subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"tool-1",
            "input":{"command":"cargo test"},
            "permission_suggestions":[{"type":"addRules","behavior":"allow",
                "destination":"localSettings",
                "rules":[{"toolName":"Bash","ruleContent":"cargo test:*"}]}]}}),
        )
        .unwrap();
    adapter
        .answer("command".into(), "allow_session".into(), vec![])
        .unwrap();
    let folder = queue(&mut adapter, "/add-dir ../other", PromptMode::Steer, true);
    for state in ["started", "completed"] {
        adapter
            .receive(json!({"type":"command_lifecycle","command_uuid":folder,"state":state}))
            .unwrap();
    }
    let now = chat::now_ms().unwrap();
    let hour = 60 * 60 * 1000;
    adapter.schedule.call(
        "job",
        "CronCreate",
        &json!({"cron":"*/10 * * * *","prompt":"Check the build","recurring":true}),
    );
    adapter.schedule.result(
        "job",
        false,
        &json!({"id":"j1","humanSchedule":"Every 10 minutes","recurring":true,
            "durable":false,"nextFireAt":now + hour}),
        "",
        now,
        None,
    );
    adapter.schedule.call(
        "wakeup",
        "ScheduleWakeup",
        &json!({"delaySeconds":3600,"reason":"watching the release","prompt":"Go on"}),
    );
    adapter.schedule.result(
        "wakeup",
        false,
        &json!({"scheduledFor":now + hour}),
        "",
        now,
        None,
    );
    background(
        &mut adapter,
        json!([{"task_id":"m1","task_type":"local_bash","description":"Watch","ambient":true}]),
    );
    choose_bypass(&mut adapter);
    end_turn(&mut adapter);
    let mut restart = restarted(&mut adapter);
    assert_eq!(
        notices(&restart.initial),
        [
            "The switch to YOLO ended something Claude was watching, 2 scheduled prompts, what you allowed for the session and folders added with /add-dir"
        ]
    );
    let body = notice_bodies(&restart.initial.events)[0];
    assert!(
        body.contains("- Every 10 minutes: Check the build\n"),
        "{body}"
    );
    assert!(body.contains(": watching the release\n"), "{body}");
    assert!(body.contains("Ask Claude to schedule them again"), "{body}");
    let ready = open(&mut restart);
    assert!(notices(&ready).is_empty(), "{:?}", ready.events);

    // A schedule cagents keeps goes on without the process.
    let mut adapter = at_rest();
    adapter.owned_schedule = true;
    adapter.schedule.call(
        "job",
        "CronCreate",
        &json!({"cron":"*/10 * * * *","prompt":"Check the build"}),
    );
    adapter.schedule.result(
        "job",
        false,
        &json!({"id":"j1","nextFireAt":now + hour}),
        "",
        now,
        None,
    );
    choose_bypass(&mut adapter);
    assert!(notices(&restarted(&mut adapter).initial).is_empty());
}

/// Claude Code reads `CLAUDE_CODE_BUBBLEWRAP` as a switch and `IS_SANDBOX`
/// exactly.
#[test]
fn a_sandbox_is_told_as_claude_code_reads_it() {
    let told = |name: &str, value: &str| {
        let mut recipe = LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: "/".into(),
            environment: Default::default(),
            unset_environment: ["IS_SANDBOX", "CLAUDE_CODE_BUBBLEWRAP"]
                .map(str::to_owned)
                .into(),
        };
        recipe.environment.insert(name.into(), value.into());
        restart::sandboxed(&recipe)
    };
    for value in ["1", "true", "YES", " on "] {
        assert!(told("CLAUDE_CODE_BUBBLEWRAP", value), "{value:?}");
    }
    for value in ["", "0", "false", "no", "2"] {
        assert!(!told("CLAUDE_CODE_BUBBLEWRAP", value), "{value:?}");
    }
    assert!(told("IS_SANDBOX", "1"));
    for value in ["", "0", "true"] {
        assert!(!told("IS_SANDBOX", value), "{value:?}");
    }
}

#[test]
fn choosing_an_asking_mode_withdraws_the_switch_and_gives_the_queue_back() {
    let mut adapter = asking();
    let first = queue(&mut adapter, "first", PromptMode::Queue, true);
    choose_bypass(&mut adapter);
    cancelled(&mut adapter, &first);
    let plan = choose(&mut adapter, "plan");
    assert_eq!(written(&plan), ["set_permission_mode", "first"]);
    answer(&mut adapter, &plan.writes[0], json!({}));
    let id = string(&plan.writes[1], "uuid").to_owned();
    cancelled(&mut adapter, &id);
    end_turn(&mut adapter);
    assert!(adapter.take_restart().is_none());

    // Chosen before the refusal arrived, it withdraws the switch as well.
    let mut adapter = at_rest();
    let bypass = choose(&mut adapter, BYPASS);
    let plan = choose(&mut adapter, "plan");
    let refused = refuse_unlaunched(&mut adapter, &bypass.writes[0]);
    assert!(errors(&refused).is_empty());
    answer(&mut adapter, &plan.writes[0], json!({}));
    assert!(!adapter.mode_pending());
    assert!(adapter.take_restart().is_none());
}

#[test]
fn a_policy_or_root_refuses_the_mode_without_a_restart() {
    let mut adapter = at_rest();
    let request = choose(&mut adapter, BYPASS);
    let refused = refuse(
        &mut adapter,
        &request.writes[0],
        "bypass_disabled",
        "Cannot set permission mode to bypassPermissions because it is disabled by settings or configuration",
    );
    assert!(errors(&refused)[0].contains("disabled by settings"));
    assert!(adapter.take_restart().is_none());

    adapter.bypass_refused_as_root = true;
    let refused = choose_bypass(&mut adapter);
    assert!(errors(&refused)[0].contains("as root"));
    assert!(chat::failure::permission::is_reported(errors(&refused)[0]));
    assert!(adapter.take_restart().is_none());
}

/// A policy set since the refusal: the new process runs, in a mode it chose.
#[test]
fn a_new_process_that_refuses_the_mode_goes_back_to_the_last_one() {
    let mut adapter = at_rest();
    adapter.reported_permission_mode = Some("plan".into());
    choose_bypass(&mut adapter);
    let mut restart = restarted(&mut adapter);
    let start = restart.initial.writes[0].clone();
    let started = answer(
        restart.adapter.as_mut(),
        &start,
        json!({"claude_code_version":"2.1.325","current_permission_mode":"default"}),
    );
    assert_eq!(modes(&started), ["manual"]);
    let refused = refuse(
        restart.adapter.as_mut(),
        &started.writes[0],
        "bypass_disabled",
        "It is disabled by settings",
    );
    assert_eq!(notices(&refused), ["Claude could not switch to YOLO"]);
    assert_eq!(refused.writes[0]["request"]["mode"], "plan");
    let plan = answer(restart.adapter.as_mut(), &refused.writes[0], json!({}));
    assert_eq!(modes(&plan), ["plan"]);
    assert!(!restart.adapter.initialization_pending());
    assert!(restart.adapter.take_restart().is_none());
}

/// Only the person's own choice restarts the process: not what Claude Code
/// reports, as a hook or a permission suggestion can make it, nor a setting
/// asked for again.
#[test]
fn a_mode_the_provider_reports_never_restarts_it() {
    let mut adapter = at_rest();
    adapter
        .receive(json!({"type":"system","subtype":"status","status":null,"permissionMode":BYPASS}))
        .unwrap();
    assert!(!adapter.mode_pending());
    assert!(adapter.take_restart().is_none());

    let request = adapter
        .control(json!({"subtype":"set_permission_mode","mode":BYPASS}))
        .unwrap();
    let refused = refuse_unlaunched(&mut adapter, &request.writes[0]);
    assert_eq!(errors(&refused).len(), 1);
    assert!(adapter.take_restart().is_none());
}

/// Whoever opens it waits for the name before anything is sent, so that comes
/// with the answer to the start, as where Claude Code resumes.
#[test]
fn a_conversation_that_is_gone_begins_anew_under_its_name() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config");
    let project = config.join("projects/-another-project");
    std::fs::create_dir_all(&project).unwrap();
    let launch = Launch {
        provider: Provider::Claude,
        session_id: Some(SESSION.into()),
        recipe: LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: root.path().canonicalize().unwrap(),
            environment: std::collections::BTreeMap::from([(
                "CLAUDE_CONFIG_DIR".into(),
                config.to_string_lossy().into_owned(),
            )]),
            unset_environment: Default::default(),
        },
        draft_model: None,
    };
    assert!(history_is_gone(&launch));
    assert!(create_unread(&launch, None).is_err());
    let settings = ResumeSettings {
        permission_mode: Some("plan".into()),
        ..ResumeSettings::default()
    };
    let (spec, adapter) = create_anew(&launch, Some(settings)).unwrap();
    let named = |arguments: &[String]| {
        arguments
            .iter()
            .filter(|argument| argument.contains(SESSION))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(
        named(&spec.arguments),
        [restart::session_argument(false, SESSION)]
    );

    // The helper makes its own adapter of what this one prepared.
    let metadata = adapter.provider_metadata();
    let prepared = metadata.prepared_claude_identity().unwrap();
    let (again, mut adapter) = create_prepared(&launch, prepared).unwrap();
    assert_eq!(again.arguments, spec.arguments);
    let start = adapter.initialize().unwrap();
    assert!(
        start.events.iter().any(|event| matches!(
            event,
            Event::Item(Item { content: ItemContent::Delivery { summary, .. }, .. })
                if summary == "Earlier messages in this conversation were lost"
        )),
        "{:?}",
        start.events
    );
    let mut step = start;
    let mut events = Vec::new();
    // Its mode is given back first.
    for _ in 0..4 {
        let Some(asked) = step.writes.first().cloned() else {
            break;
        };
        let answer = json!({"type":"control_response","response":{
            "subtype":"success","request_id":asked["request_id"],
            "response":{"model":"launch-model","claude_code_version":"2.1.354"}
        }});
        step = adapter.receive(answer).unwrap();
        events.append(&mut step.events);
    }
    assert!(events.contains(&Event::Ready(true)), "{events:?}");
    assert!(
        events.contains(&Event::Session {
            id: SESSION.into(),
            title: None,
        }),
        "{events:?}"
    );
}

#[test]
fn a_chat_left_in_the_mode_reopens_in_it_and_other_launches_are_unchanged() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("project");
    std::fs::create_dir(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let config = root.path().join("config");
    let project = config.join("projects").join(
        cwd.to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect::<String>(),
    );
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join(format!("{SESSION}.jsonl")),
        format!(
            "{}\n",
            json!({"type":"user","uuid":"prompt","parentUuid":null,"sessionId":SESSION,"message":{"content":"Kept prompt"}})
        ),
    )
    .unwrap();
    let launch = Launch {
        provider: Provider::Claude,
        session_id: Some(SESSION.into()),
        recipe: crate::model::LaunchRecipe {
            program: "claude".into(),
            arguments: vec!["--permission-mode".into(), "default".into()],
            working_directory: cwd,
            environment: std::collections::BTreeMap::from([
                (
                    "CLAUDE_CONFIG_DIR".into(),
                    config.to_string_lossy().into_owned(),
                ),
                // Whoever runs the test, Claude Code would start in the mode.
                ("IS_SANDBOX".into(), "1".into()),
            ]),
            unset_environment: Default::default(),
        },
        draft_model: None,
    };
    let left_in = |mode: &str| ResumeSettings {
        permission_mode: Some(mode.into()),
        ..ResumeSettings::default()
    };
    let (asking, _) = create_unread(&launch, None).unwrap();
    assert!(
        !asking
            .arguments
            .iter()
            .any(|argument| argument == BYPASS || argument.contains("skip-permissions"))
    );
    for mode in ["manual", "acceptEdits", "plan", "auto"] {
        let (spec, _) = create_unread(&launch, Some(left_in(mode))).unwrap();
        assert_eq!(spec.arguments, asking.arguments, "{mode}");
        let narrowed = left_in(BYPASS).in_permission_mode(mode.into());
        let (spec, _) = create_unread(&launch, Some(narrowed)).unwrap();
        assert_eq!(spec.arguments, asking.arguments, "{mode}");
    }

    let (spec, adapter) = create_unread(&launch, Some(left_in(BYPASS))).unwrap();
    let mut expected = asking.arguments.clone();
    expected.extend(restart::bypass_arguments());
    assert_eq!(spec.arguments, expected);
    assert_eq!(launch.recipe.arguments, ["--permission-mode", "default"]);
    let prepared = adapter
        .provider_metadata()
        .prepared_claude_identity()
        .unwrap();
    assert!(prepared.validate(&launch).is_ok());
}

fn next_modes(events: &[Event]) -> Vec<Option<String>> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::NextPermissionMode(mode) => Some(mode.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_mode_picked_during_a_turn_shows_as_the_next_turns() {
    let mut adapter = asking();
    // Picking bypass mid-turn emits NextPermissionMode once Claude refuses it.
    let awaited = choose_bypass(&mut adapter);
    assert_eq!(next_modes(&awaited.events), [Some(BYPASS.to_owned())]);

    // Picking back to the mode in force clears NextPermissionMode.
    let back = choose(&mut adapter, "manual");
    assert_eq!(next_modes(&back.events), [None]);
    answer(&mut adapter, &back.writes[0], json!({}));

    // Picking bypass again and replacing it with another mode clears it too.
    let awaited = choose_bypass(&mut adapter);
    assert_eq!(next_modes(&awaited.events), [Some(BYPASS.to_owned())]);
    let plan = choose(&mut adapter, "plan");
    assert_eq!(next_modes(&plan.events), [None]);
    answer(&mut adapter, &plan.writes[0], json!({}));

    // Picking bypass, finishing the turn, and restarting keeps it until ready.
    let awaited = choose_bypass(&mut adapter);
    assert_eq!(next_modes(&awaited.events), [Some(BYPASS.to_owned())]);
    end_turn(&mut adapter);
    let mut restart = restarted(&mut adapter);
    assert!(next_modes(&restart.initial.events).is_empty());
    assert!(restart.adapter.mode_pending());
    let opened = open(&mut restart);
    let cleared = opened
        .events
        .iter()
        .position(|event| matches!(event, Event::NextPermissionMode(None)))
        .expect("ready clears NextPermissionMode");
    let ready_at = opened
        .events
        .iter()
        .position(|event| matches!(event, Event::Ready(true)))
        .expect("replacement reaches ready");
    assert!(cleared < ready_at, "{:?}", opened.events);
    assert!(!restart.adapter.mode_pending());
}

#[test]
fn a_pick_while_the_restart_starts_or_a_failed_restart_clears_the_next_permission_mode() {
    // Picking another mode while the replacement process starts clears it immediately.
    let mut adapter = at_rest();
    choose_bypass(&mut adapter);
    let mut restart = restarted(&mut adapter);
    let plan = choose(restart.adapter.as_mut(), "plan");
    assert_eq!(next_modes(&plan.events), [None]);
    assert!(restart.adapter.settle_mode_at_exit().is_empty());

    // A replacement process that refuses bypass clears NextPermissionMode.
    let mut adapter = at_rest();
    adapter.reported_permission_mode = Some("plan".into());
    choose_bypass(&mut adapter);
    let mut restart = restarted(&mut adapter);
    let start = restart.initial.writes[0].clone();
    let started = answer(
        restart.adapter.as_mut(),
        &start,
        json!({"claude_code_version":"2.1.325","current_permission_mode":"default"}),
    );
    let refused = refuse(
        restart.adapter.as_mut(),
        &started.writes[0],
        "bypass_disabled",
        "It is disabled by settings",
    );
    assert_eq!(next_modes(&refused.events), [None]);
    assert!(restart.adapter.settle_mode_at_exit().is_empty());

    // Closing mid-turn or while the replacement process starts clears it via exit settlement
    // without clearing mode_pending.
    let mut adapter = asking();
    choose_bypass(&mut adapter);
    assert_eq!(next_modes(&adapter.settle_mode_at_exit()), [None]);
    assert!(adapter.settle_mode_at_exit().is_empty());
    assert!(adapter.mode_pending());

    let mut adapter = at_rest();
    choose_bypass(&mut adapter);
    let mut restart = restarted(&mut adapter);
    assert_eq!(next_modes(&restart.adapter.settle_mode_at_exit()), [None]);
    assert!(restart.adapter.settle_mode_at_exit().is_empty());
    assert!(restart.adapter.mode_pending());

    // Fatal initialize error on a replacement process clears NextPermissionMode directly
    // (after the optional promptSuggestions retry).
    let mut adapter = at_rest();
    choose_bypass(&mut adapter);
    let mut restart = restarted(&mut adapter);
    let start = restart.initial.writes[0].clone();
    let init_retry = refuse(
        restart.adapter.as_mut(),
        &start,
        "init_failed",
        "Initialization failed",
    );
    assert!(next_modes(&init_retry.events).is_empty());
    let init_failed = refuse(
        restart.adapter.as_mut(),
        &init_retry.writes[0],
        "init_failed",
        "Initialization failed",
    );
    assert_eq!(next_modes(&init_failed.events), [None]);
    assert!(restart.adapter.settle_mode_at_exit().is_empty());

    // Picking BYPASS again while the replacement process starts clears it on
    // completion or refusal.
    for refused_pick in [false, true] {
        let mut adapter = at_rest();
        choose_bypass(&mut adapter);
        let mut restart = restarted(&mut adapter);
        let start = restart.initial.writes[0].clone();
        let again = choose(restart.adapter.as_mut(), BYPASS);
        assert!(next_modes(&again.events).is_empty());
        let _started = answer(
            restart.adapter.as_mut(),
            &start,
            json!({"claude_code_version":"2.1.325","current_permission_mode":BYPASS}),
        );
        let done = if refused_pick {
            refuse(
                restart.adapter.as_mut(),
                &again.writes[0],
                "bypass_disabled",
                "Disabled",
            )
        } else {
            answer(restart.adapter.as_mut(), &again.writes[0], json!({}))
        };
        assert_eq!(next_modes(&done.events), [None], "refused={refused_pick}");
    }

    // Picking another mode while set_permission_mode(BYPASS) is in flight emits no NextPermissionMode.
    let mut adapter = asking();
    let bypass_req = choose(&mut adapter, BYPASS);
    let plan_req = choose(&mut adapter, "plan");
    let refused = refuse_unlaunched(&mut adapter, &bypass_req.writes[0]);
    assert!(next_modes(&bypass_req.events).is_empty());
    assert!(next_modes(&plan_req.events).is_empty());
    assert!(next_modes(&refused.events).is_empty());

    // A withdrawn unconfirmed permission settings change clears it too.
    let mut adapter = asking();
    let deny = adapter.command(deny_rule()).unwrap();
    let awaited = choose_bypass(&mut adapter);
    assert_eq!(next_modes(&awaited.events), [Some(BYPASS.to_owned())]);
    let failed = refuse(&mut adapter, &deny.writes[0], "failed", "Nope");
    assert_eq!(next_modes(&failed.events), [None]);

    // A conversation reset (/clear) while bypass is awaited re-emits it after Reset.
    let mut adapter = asking();
    choose_bypass(&mut adapter);
    let cleared = adapter
        .receive(json!({
            "type": "conversation_reset",
            "session_id": SESSION,
        }))
        .unwrap();
    let reset_at = cleared
        .events
        .iter()
        .position(|event| matches!(event, Event::Reset { .. }))
        .expect("reset emitted");
    let reemitted_at = cleared
        .events
        .iter()
        .position(|event| matches!(event, Event::NextPermissionMode(Some(mode)) if mode == BYPASS))
        .expect("NextPermissionMode re-emitted after reset");
    assert!(reset_at < reemitted_at, "{:?}", cleared.events);
}

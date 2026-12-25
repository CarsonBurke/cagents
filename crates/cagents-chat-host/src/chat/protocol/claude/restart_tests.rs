//! Choosing bypassPermissions in a chat whose process was launched in
//! another mode: the conversation goes on in a new process, at rest.

use super::send_now_tests::{queue, working};
use super::*;
use crate::chat::protocol::ProviderRestart;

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
    assert!(adapter.take_restart().is_none());

    background(&mut adapter, json!([]));
    assert!(
        adapter.take_restart().is_none(),
        "Claude Code may start a turn on the work's report"
    );
    let due = adapter.outcome_deadline().unwrap();
    assert!(adapter.expire_outcome(due).is_none());
    let restart = restarted(&mut adapter);
    assert!(
        restart
            .initial
            .events
            .iter()
            .any(|event| matches!(event, Event::ItemsRemoved { ids } if ids.len() == 1))
    );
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

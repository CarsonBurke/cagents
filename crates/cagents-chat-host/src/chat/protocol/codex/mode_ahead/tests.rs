use super::super::tests::adapter;
use super::super::{Adapter, Command};
use super::*;
use serde_json::{Value, json};

const TURN: &str = "turn-1";

/// A thread in `mode`, with a turn under way.
fn working(mode: &str) -> Codex {
    let mut codex = adapter();
    codex
        .confirmed_policy
        .config_read(&json!({"config":{}}), false);
    report(&mut codex, "never", "dangerFullAccess");
    codex.confirmed_policy.attached(&json!({
        "approvalPolicy":"never","sandbox":{"type":"dangerFullAccess"},
        "activePermissionProfile":null}));
    if codex.permission_mode.as_deref() != Some(mode) {
        pick(&mut codex, mode);
    }
    // As it is once no turn could still begin in the mode before.
    codex.settling = None;
    boundary(&mut codex, "turn/started", TURN);
    assert_eq!(codex.permission_mode.as_deref(), Some(mode));
    codex
}

fn asking() -> Codex {
    working("readOnly")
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

fn boundary(codex: &mut Codex, method: &str, turn: &str) -> Step {
    let status = if method == "turn/started" {
        "inProgress"
    } else {
        "completed"
    };
    codex
        .receive(json!({"method":method,"params":{
            "threadId":"thread-exact","turn":{"id":turn,"status":status,"items":[]}}}))
        .unwrap()
}

/// The person picks `mode`, and Codex takes it for the turns that follow.
fn pick(codex: &mut Codex, mode: &str) -> Step {
    let picked = codex.mode_chosen_by_person(mode.into()).unwrap();
    let asked = picked
        .writes
        .iter()
        .find(|frame| frame["method"] == "thread/settings/update")
        .expect("Codex is asked at once")
        .clone();
    let mut answered = codex
        .receive(json!({"id":asked["id"],"result":{}}))
        .unwrap();
    let (approval, sandbox) = permission_settings(mode).unwrap();
    let reported = report(codex, approval, sandbox);
    answered.events.extend(reported.events);
    answered.writes.extend(reported.writes);
    answered
}

fn ask(codex: &mut Codex, method: &str, params: Value) -> Step {
    let mut asked = json!({"threadId":"thread-exact","turnId":TURN,"itemId":"item"});
    asked
        .as_object_mut()
        .unwrap()
        .extend(params.as_object().unwrap().clone());
    codex
        .receive(json!({"id":"ask","method":method,"params":asked}))
        .unwrap()
}

fn command(codex: &mut Codex, params: Value) -> Step {
    let mut asked = json!({"command":"cargo test","cwd":"/project"});
    asked
        .as_object_mut()
        .unwrap()
        .extend(params.as_object().unwrap().clone());
    ask(codex, "item/commandExecution/requestApproval", asked)
}

fn change(codex: &mut Codex, path: &Path, params: Value) -> Step {
    codex
        .receive(json!({"method":"item/started","params":{
            "threadId":"thread-exact","turnId":TURN,
            "item":{"type":"fileChange","id":"item","status":"inProgress",
                "changes":[{"path":path,"diff":"new","kind":{"type":"add"}}]}}}))
        .unwrap();
    ask(codex, "item/fileChange/requestApproval", params)
}

/// What cagents answered Codex's request.
fn answered(step: &Step) -> Option<&Value> {
    step.writes
        .iter()
        .find(|frame| frame["id"] == "ask" && frame["method"].is_null())
        .map(|frame| &frame["result"])
}

#[track_caller]
fn allowed(step: &Step) {
    assert_eq!(answered(step), Some(&json!({"decision":"accept"})));
    assert!(
        !step
            .events
            .iter()
            .any(|event| matches!(event, Event::Request(_) | Event::RequestResolved { .. })),
        "nothing appears and goes again"
    );
}

#[track_caller]
fn shown(step: &Step) {
    assert_eq!(answered(step), None);
    assert!(
        step.events
            .iter()
            .any(|event| matches!(event, Event::Request(_))),
        "the person is asked"
    );
}

fn modes(step: &Step) -> (Option<Option<&str>>, Option<Option<&str>>) {
    let mut modes = (None, None);
    for event in &step.events {
        match event {
            Event::PermissionMode(mode) => modes.0 = Some(mode.as_deref()),
            Event::NextPermissionMode(mode) => modes.1 = Some(mode.as_deref()),
            _ => {}
        }
    }
    modes
}

/// The mode the chat says the turn has, and the one it says follows.
fn told(codex: &Codex) -> (Option<&str>, Option<&str>) {
    (codex.mode_shown(), codex.next_mode_told.as_deref())
}

#[test]
fn a_turn_keeps_its_mode_until_it_ends_and_the_next_has_the_one_picked() {
    let mut codex = asking();
    let picked = pick(&mut codex, "yolo");
    assert_eq!(modes(&picked), (Some(Some("readOnly")), Some(Some("yolo"))));
    let offered = codex.capabilities().permission_modes;
    assert_eq!(offered, ["readOnly", "workspaceWrite", "yolo"]);
    let ended = boundary(&mut codex, "turn/completed", TURN);
    assert_eq!(modes(&ended), (Some(Some("yolo")), Some(None)));
    boundary(&mut codex, "turn/started", "turn-2");
    // Codex itself never asks there, and nothing is answered for the person.
    shown(&command(&mut codex, json!({"turnId":"turn-2"})));
}

#[test]
fn only_the_persons_own_pick_allows_more_during_a_turn() {
    let mut codex = asking();
    let mode = || "yolo".to_owned();
    codex
        .command(Command::SetPermissionMode { mode: mode() })
        .expect_err("an agent or the daemon asks for it");
    shown(&command(&mut codex, json!({})));
    codex.mode_chosen_by_person(mode()).unwrap();
}

#[test]
fn full_access_allows_what_the_turn_asks_and_what_it_asked_already() {
    let mut codex = asking();
    shown(&command(&mut codex, json!({})));
    let picked = codex.mode_chosen_by_person("yolo".into()).unwrap();
    assert_eq!(answered(&picked), None, "Codex can still refuse the mode");
    let update = picked.writes[0].clone();
    codex
        .receive(json!({"id":update["id"],"result":{}}))
        .unwrap();
    let taken = report(&mut codex, "never", "dangerFullAccess");
    assert_eq!(answered(&taken), Some(&json!({"decision":"accept"})));
    assert!(
        taken
            .events
            .iter()
            .any(|event| matches!(event, Event::RequestResolved { .. })),
        "the one on screen goes"
    );
    allowed(&command(&mut codex, json!({})));
    allowed(&change(&mut codex, Path::new("/elsewhere/new"), json!({})));
    allowed(&command(
        &mut codex,
        json!({"command":null,"networkApprovalContext":{"host":"crates.io","protocol":"https"},
            "reason":"Network access to \"crates.io\" requires approval"}),
    ));
}

#[test]
fn full_access_gives_no_answer_that_outlasts_the_turn() {
    let mut codex = asking();
    pick(&mut codex, "yolo");
    let access = json!({"permissions":{"network":{"enabled":true}}});
    let step = ask(&mut codex, "item/permissions/requestApproval", access);
    assert_eq!(answered(&step).unwrap()["scope"], "turn");
    shown(&command(
        &mut codex,
        json!({"availableDecisions":["acceptForSession","decline"]}),
    ));
    let mut codex = asking();
    pick(&mut codex, "yolo");
    allowed(&command(
        &mut codex,
        json!({"availableDecisions":["acceptForSession","accept","decline"]}),
    ));
    shown(&change(
        &mut codex,
        Path::new("/project/new"),
        json!({"grantRoot":"/project"}),
    ));
}

/// Codex can't take it back from a turn, so the chat doesn't say that the turn
/// has the mode it began in.
#[test]
fn access_given_to_the_turn_stays_until_it_ends() {
    let mut codex = asking();
    pick(&mut codex, "yolo");
    let access = || json!({"permissions":{"network":{"enabled":true}}});
    let method = "item/permissions/requestApproval";
    let given = ask(&mut codex, method, access());
    assert_eq!(modes(&given), (Some(None), None));
    let again = ask(&mut codex, method, access());
    assert_eq!(modes(&again), (None, None), "it is told once");
    pick(&mut codex, "readOnly");
    assert_eq!(told(&codex), (None, Some("readOnly")));
    shown(&command(&mut codex, json!({})));
    let ended = boundary(&mut codex, "turn/completed", TURN);
    assert_eq!(modes(&ended), (Some(Some("readOnly")), Some(None)));

    // Where none was given, nothing differs from the mode picked.
    let mut codex = asking();
    pick(&mut codex, "yolo");
    allowed(&command(&mut codex, json!({})));
    pick(&mut codex, "readOnly");
    assert_eq!(told(&codex), (Some("readOnly"), None));
}

#[test]
fn what_full_access_itself_refuses_or_does_not_know_is_shown() {
    for params in [
        json!({"command":"git push","reason":"`git push` requires approval by policy"}),
        json!({"command":"git push","reason":"`git push` requires approval: it publishes"}),
        json!({"command":"rm -rf target"}),
        json!({"command":"bash -lc 'cd x && /bin/r\"m\" target --force'"}),
        json!({"command":"rm target -Rf"}),
        json!({"kind":"writeStdin"}),
        json!({"kind":"humanCommand"}),
        json!({"kind":"later"}),
        json!({"kind":7}),
        json!({"command":null}),
    ] {
        let mut codex = asking();
        pick(&mut codex, "yolo");
        shown(&command(&mut codex, params));
    }
    for command_line in ["rm target", "cargo fmt", "farm -f", "ls -f"] {
        let mut codex = asking();
        pick(&mut codex, "yolo");
        allowed(&command(&mut codex, json!({"command":command_line})));
    }
}

#[test]
fn a_tools_call_is_allowed_once_and_forms_and_questions_stay_the_persons() {
    let form = |meta: Value, properties: Value| {
        json!({"serverName":"files","mode":"form","message":"Allow?","_meta":meta,
            "requestedSchema":{"type":"object","properties":properties}})
    };
    let approval = json!({"codex_approval_kind":"mcp_tool_call","persist":["session","always"]});
    let method = "mcpServer/elicitation/request";
    let mut codex = asking();
    pick(&mut codex, "yolo");
    let step = ask(&mut codex, method, form(approval.clone(), json!({})));
    let answer = answered(&step).unwrap();
    assert_eq!(answer["action"], "accept");
    assert!(answer["_meta"].is_null(), "only this call");
    let field = json!({"name":{"type":"string"}});
    for asked in [form(Value::Null, json!({})), form(approval, field)] {
        let mut codex = asking();
        pick(&mut codex, "yolo");
        shown(&ask(&mut codex, method, asked));
    }
    shown(&ask(
        &mut codex,
        "item/tool/requestUserInput",
        json!({"questions":[{"id":"q","header":"Which","question":"Which?",
            "options":[{"label":"One","description":""}]}]}),
    ));
}

#[test]
fn another_turns_request_is_never_answered() {
    let mut codex = asking();
    pick(&mut codex, "yolo");
    shown(&command(&mut codex, json!({"turnId":"turn-0"})));
    shown(&command(&mut codex, json!({"turnId":null})));
    // One that starts before the first is reported to have ended.
    boundary(&mut codex, "turn/started", "turn-2");
    shown(&command(&mut codex, json!({"turnId":"turn-2"})));
    shown(&command(&mut codex, json!({})));
}

#[test]
fn a_stricter_pick_ends_it_before_codex_has_heard_of_it() {
    let mut codex = asking();
    pick(&mut codex, "yolo");
    allowed(&command(&mut codex, json!({})));
    codex.mode_chosen_by_person("readOnly".into()).unwrap();
    shown(&command(&mut codex, json!({})));

    // Picked while the wider one is still on its way: that one's answer and
    // report give nothing.
    let mut codex = asking();
    let picked = codex.mode_chosen_by_person("yolo".into()).unwrap();
    codex.mode_chosen_by_person("readOnly".into()).unwrap();
    codex
        .receive(json!({"id":picked.writes[0]["id"],"result":{}}))
        .unwrap();
    report(&mut codex, "never", "dangerFullAccess");
    shown(&command(&mut codex, json!({})));

    // An unknown mode, or one an agent asks for, ends it as well.
    let mut codex = asking();
    pick(&mut codex, "yolo");
    codex.mode_chosen_by_person("future".into()).unwrap_err();
    shown(&command(&mut codex, json!({})));
}

#[test]
fn a_mode_changed_elsewhere_ends_it() {
    let mut codex = asking();
    pick(&mut codex, "yolo");
    report(&mut codex, "on-request", "workspaceWrite");
    shown(&command(&mut codex, json!({})));
    report(&mut codex, "never", "dangerFullAccess");
    shown(&command(&mut codex, json!({})));
}

#[test]
fn stopping_the_turn_ends_it() {
    let mut codex = asking();
    pick(&mut codex, "yolo");
    codex.command(Command::Interrupt).unwrap();
    shown(&command(&mut codex, json!({})));
}

#[test]
fn a_mode_codex_refuses_answers_nothing() {
    let mut codex = asking();
    let picked = codex.mode_chosen_by_person("yolo".into()).unwrap();
    let refused = codex
        .receive(json!({"id":picked.writes[0]["id"],
            "error":{"code":-32600,"message":"not allowed here"}}))
        .unwrap();
    assert_eq!(answered(&refused), None);
    shown(&command(&mut codex, json!({})));
    assert_eq!(codex.permission_mode.as_deref(), Some("readOnly"));
}

#[test]
fn a_new_connection_starts_without_it() {
    let mut codex = asking();
    pick(&mut codex, "yolo");
    codex.initialize().unwrap();
    assert!(codex.ahead.is_none());
}

/// Working in `mode` for the thread.
fn subagent(codex: &mut Codex, mode: Option<&str>) {
    let mut child = adapter();
    child.thread = Some("child".into());
    child.is_child = true;
    child.permission_mode = mode.map(str::to_owned);
    codex.children.insert("child".into(), Box::new(child));
    codex
        .receive(json!({"method":"turn/started","params":{"threadId":"child",
            "turn":{"id":"child-turn","status":"inProgress","items":[]}}}))
        .unwrap();
}

#[test]
fn a_subagent_being_stopped_is_allowed_nothing() {
    let mut codex = asking();
    subagent(&mut codex, Some("readOnly"));
    pick(&mut codex, "yolo");
    let asked = || json!({"threadId":"child","turnId":"child-turn"});
    let step = command(&mut codex, asked());
    assert!(answered(&step).is_some());
    codex
        .command(Command::StopSubagent { id: "child".into() })
        .unwrap();
    let step = command(&mut codex, asked());
    assert_eq!(answered(&step), None);
    // The others go on.
    allowed(&command(&mut codex, json!({})));
}

const ACCESS: &str = "item/permissions/requestApproval";

#[test]
fn a_grant_names_its_holder_even_when_the_selected_mode_does_not_change() {
    use chat::permission_mode::{GrantHolder, GrantedAccess};
    let extra = |holder, workspace_edits| {
        Some(GrantedAccess {
            holder,
            turn_mode: (holder != GrantHolder::Subagents).then(|| "readOnly".into()),
            workspace_edits,
        })
    };
    let mut codex = asking();
    subagent(&mut codex, Some("readOnly"));
    pick(&mut codex, "yolo");
    for (holder, params) in [
        (
            GrantHolder::Turn,
            json!({"permissions":{"network":{"enabled":true}}}),
        ),
        (
            GrantHolder::Both,
            json!({"threadId":"child","turnId":"child-turn","permissions":{"network":{"enabled":true}}}),
        ),
    ] {
        let given = ask(&mut codex, ACCESS, params);
        assert!(answered(&given).is_some());
        assert_eq!(codex.access_told, extra(holder, false));
        assert!(
            given
                .events
                .contains(&Event::GrantedAccess(extra(holder, false)))
        );
    }
    pick(&mut codex, "workspaceWrite");
    // This narrows the thread's YOLO policy. It cannot take effect in
    // this turn, even though the turn originally began in read only.
    assert_eq!(codex.access_told, extra(GrantHolder::Both, false));
    let folder = tempfile::tempdir().unwrap();
    codex.cwd = folder.path().to_owned();
    shown(&change(&mut codex, &folder.path().join("new"), json!({})));
    let ended = boundary(&mut codex, "turn/completed", TURN);
    assert!(
        ended
            .events
            .contains(&Event::GrantedAccess(extra(GrantHolder::Subagents, false)))
    );
    assert_eq!(codex.access_told, extra(GrantHolder::Subagents, false));
    let ended = child_boundary(&mut codex, "turn/completed", "child-turn");
    assert!(ended.events.contains(&Event::GrantedAccess(None)));
    assert_eq!(codex.access_told, None);
}

/// A fresh turn can change permissions without affecting a previous child's grant.
fn working_with_granted_child(mode: &str) -> Codex {
    let mut codex = working(mode);
    subagent(&mut codex, Some("readOnly"));
    codex.take_over_given(&json!([{"threadId":"child","turnId":"child-turn"}]));
    codex.tell_next_mode(&mut Step::default());
    codex
}

#[test]
fn a_subagents_grant_does_not_hide_a_later_turns_own_permissions() {
    use chat::permission_mode::GrantHolder;
    for mode in ["workspaceWrite", "yolo"] {
        let mut codex = working_with_granted_child(mode);
        pick(&mut codex, "readOnly");
        let access = codex.access_told.as_ref().unwrap();
        assert_eq!(access.holder, GrantHolder::Subagents);
        assert_eq!(access.turn_mode.as_deref(), Some(mode));
        assert!(!access.workspace_edits);
        assert_eq!(told(&codex).1, Some("readOnly"));
        child_boundary(&mut codex, "turn/completed", "child-turn");
        assert_eq!(codex.access_told, None);
        assert_eq!(told(&codex), (Some(mode), Some("readOnly")));
    }
}

#[test]
fn a_later_read_only_turn_can_allow_edits_while_a_subagent_keeps_its_grant() {
    let mut codex = working_with_granted_child("readOnly");
    let folder = tempfile::tempdir().unwrap();
    codex.cwd = folder.path().to_owned();
    pick(&mut codex, "workspaceWrite");
    let access = codex.access_told.as_ref().unwrap();
    assert_eq!(access.turn_mode.as_deref(), Some("readOnly"));
    assert!(access.workspace_edits);
    allowed(&change(&mut codex, &folder.path().join("new"), json!({})));
    shown(&command(&mut codex, json!({})));

    // An unknown profile can require approval even for changes in the folder.
    let mut codex = working_with_granted_child("readOnly");
    codex.cwd = folder.path().to_owned();
    pick(&mut codex, "workspaceWrite");
    codex.confirmed_policy.config_asked();
    codex.tell_next_mode(&mut Step::default());
    assert!(!codex.access_told.as_ref().unwrap().workspace_edits);
    shown(&change(&mut codex, &folder.path().join("new"), json!({})));
}

#[test]
fn extra_access_survives_a_reconnect_before_any_child_is_listed_and_clears_at_exit() {
    let mut previous = given_access(json!({"threadId":"child","turnId":"child-turn"}));
    boundary(&mut previous, "turn/completed", TURN);
    let (mut next, _) = next_process(&previous.left_told, None);
    assert_eq!(
        next.access_told.as_ref().map(|grant| grant.holder),
        Some(chat::permission_mode::GrantHolder::Subagents)
    );
    assert!(next.settle_at_exit().contains(&Event::GrantedAccess(None)));
    assert_eq!(next.access_told, None);
}

/// `codex` in a turn in which YOLO was picked, and then read only again. Before
/// that, `asks` was given access.
fn given_access(asks: Value) -> Codex {
    let mut codex = asking();
    subagent(&mut codex, Some("readOnly"));
    pick(&mut codex, "yolo");
    let mut params = json!({"permissions":{"network":{"enabled":true}}});
    params
        .as_object_mut()
        .unwrap()
        .extend(asks.as_object().unwrap().clone());
    assert!(answered(&ask(&mut codex, ACCESS, params)).is_some());
    pick(&mut codex, "readOnly");
    assert_eq!(told(&codex), (None, Some("readOnly")));
    codex
}

fn child_boundary(codex: &mut Codex, method: &str, turn: &str) -> Step {
    codex
        .receive(json!({"method":method,"params":{"threadId":"child",
            "turn":{"id":turn,"status":"completed","items":[]}}}))
        .unwrap()
}

#[test]
fn access_given_to_a_subagent_stays_until_its_own_turn_ends() {
    let in_child = || json!({"threadId":"child","turnId":"child-turn"});
    let mut codex = given_access(in_child());
    let ended = boundary(&mut codex, "turn/completed", TURN);
    assert_eq!(modes(&ended).0.flatten(), None, "the subagent still has it");
    assert_eq!(told(&codex), (None, Some("readOnly")));
    // The next turn has the mode picked, once none could still begin in the one
    // before, but the chat still has more than that.
    codex.settling = None;
    boundary(&mut codex, "turn/started", "turn-2");
    assert_eq!(told(&codex), (None, Some("readOnly")));
    let ended = child_boundary(&mut codex, "turn/completed", "child-turn");
    assert_eq!(modes(&ended), (Some(Some("readOnly")), Some(None)));

    // Full access is no less than what it has.
    let mut codex = asking();
    subagent(&mut codex, Some("readOnly"));
    pick(&mut codex, "yolo");
    let mut params = in_child();
    params["permissions"] = json!({"network":{"enabled":true}});
    ask(&mut codex, ACCESS, params);
    boundary(&mut codex, "turn/completed", TURN);
    assert_eq!(told(&codex), (Some("yolo"), None));
    let grant = codex.access_told.as_ref().unwrap();
    assert_eq!(grant.holder, chat::permission_mode::GrantHolder::Subagents);
    assert_eq!(grant.turn_mode, None);
    // A mode picked once the turn is over is.
    pick(&mut codex, "readOnly");
    codex.settling = None;
    codex.permission_mode = Some("readOnly".into());
    codex.tell_next_mode(&mut Step::default());
    assert_eq!(told(&codex), (None, Some("readOnly")));
}

/// The next process of the thread, on a server that was kept, where `turn` runs.
fn next_process(left: &str, turn: Option<&str>) -> (Codex, Step) {
    let mut codex = adapter();
    codex.take_over(left);
    codex.initialize().unwrap();
    codex.tell_next_mode(&mut Step::default());
    let attach = Pending::Attach {
        renamed: None,
        source_order: 0,
    };
    codex
        .call(&mut Step::default(), "thread/resume", json!({}), attach)
        .unwrap();
    let id = format!("cagents-{}", codex.next_id);
    let status = if turn.is_some() { "active" } else { "idle" };
    let turns: Vec<_> = turn
        .iter()
        .map(|turn| json!({"id":turn,"status":"inProgress","items":[]}))
        .collect();
    let step = codex
        .receive(json!({"id":id,"result":{
            "thread":{"id":"thread-exact","canAcceptDirectInput":true,"status":{"type":status}},
            "approvalPolicy":"on-request","sandbox":{"type":"readOnly"},"model":"model",
            "activePermissionProfile":null,
            "initialTurnsPage":{"data":turns,"nextCursor":null}}}))
        .unwrap();
    (codex, step)
}

#[test]
fn a_turn_with_more_access_is_known_after_a_new_connection() {
    let codex = given_access(json!({}));
    let left = codex.left_told.clone();
    assert_eq!(
        serde_json::from_str::<Value>(&left).unwrap()["given"],
        json!([{"threadId":"thread-exact","turnId":TURN}])
    );
    let (mut next, opened) = next_process(&left, Some(TURN));
    assert_eq!(modes(&opened), (Some(None), Some(Some("readOnly"))));
    shown(&command(&mut next, json!({})));
    let ended = boundary(&mut next, "turn/completed", TURN);
    assert_eq!(modes(&ended), (Some(Some("readOnly")), Some(None)));

    // Another turn has the mode of the thread, and so has one that was given
    // nothing.
    for (left, turn) in [(&*left, Some("turn-2")), (&*left, None), ("", Some(TURN))] {
        let (next, _) = next_process(left, turn);
        assert_eq!(told(&next), (Some("readOnly"), None), "{turn:?}");
    }
}

#[test]
fn nothing_is_left_once_the_turn_with_more_access_ended() {
    let mut codex = given_access(json!({}));
    boundary(&mut codex, "turn/completed", TURN);
    assert_eq!(codex.left_told, "");
}

fn given_to_child() -> String {
    let mut codex = given_access(json!({"threadId":"child","turnId":"child-turn"}));
    boundary(&mut codex, "turn/completed", TURN);
    std::mem::take(&mut codex.left_told)
}

fn request_id(step: &Step, method: &str) -> Value {
    step.writes
        .iter()
        .find(|frame| frame["method"] == method)
        .unwrap()["id"]
        .clone()
}

fn active_child() -> Value {
    json!({"id":"child","parentThreadId":"thread-exact","status":{"type":"active"}})
}

/// At the list request, or at the child's own read where it was listed running.
fn looking_for_child(left: &str, listed: bool) -> (Codex, Value) {
    let (mut next, opened) = next_process(left, None);
    let list = request_id(&opened, "thread/list");
    if !listed {
        return (next, list);
    }
    let step = next
        .receive(json!({"id":list,"result":{
        "data":[active_child()],"nextCursor":null}}))
        .unwrap();
    assert_eq!(told(&next), (None, Some("readOnly")));
    (next, request_id(&step, "thread/resume"))
}

fn unavailable(id: Value) -> Value {
    json!({"id":id,"error":{"code":-32603,"message":"unavailable"}})
}

fn child_status(kind: &str) -> Value {
    json!({"method":"thread/status/changed","params":{"threadId":"child","status":{"type":kind}}})
}

fn same_turn_started() -> Value {
    json!({"method":"turn/started","params":{"threadId":"child",
        "turn":{"id":"child-turn","status":"inProgress","items":[]}}})
}

#[track_caller]
fn still_waiting(next: &Codex, step: &Step, left: &str) {
    assert_eq!(modes(step), (None, None));
    assert_eq!(told(next), (None, Some("readOnly")));
    assert_eq!(next.left_told, left);
    assert_eq!(
        next.access_told.as_ref().map(|grant| grant.holder),
        Some(chat::permission_mode::GrantHolder::Subagents)
    );
}

#[test]
fn a_subagent_with_more_access_is_awaited_by_a_new_connection() {
    let left = given_to_child();
    let (mut next, _) = next_process(&left, None);
    assert_eq!(told(&next), (None, Some("readOnly")));
    subagent(&mut next, Some("readOnly"));
    assert_eq!(told(&next), (None, Some("readOnly")));
    child_boundary(&mut next, "turn/completed", "child-turn");
    assert_eq!(told(&next), (Some("readOnly"), None));

    let (mut next, list) = looking_for_child(&left, false);
    let listed = next
        .receive(json!({"id":list,"result":{"data":[],"nextCursor":null}}))
        .unwrap();
    assert_eq!(
        modes(&listed),
        (Some(Some("readOnly")), Some(None)),
        "it is gone"
    );

    // Either the thread listing fails outright, or it names a running
    // child whose own read fails before any live activity reaches us.
    for listed in [false, true] {
        for end in [
            child_status("idle"),
            child_status("systemError"),
            json!({"method":"thread/closed","params":{"threadId":"child"}}),
            json!({"method":"thread/deleted","params":{"threadId":"child"}}),
            json!({"method":"turn/completed","params":{"threadId":"child",
                "turn":{"id":"child-turn","status":"completed","items":[]}}}),
            json!({"method":"turn/started","params":{"threadId":"child",
                "turn":{"id":"later","status":"inProgress","items":[]}}}),
        ] {
            let (mut next, id) = looking_for_child(&left, listed);
            let failed = next.receive(unavailable(id)).unwrap();
            still_waiting(&next, &failed, &left);
            assert_eq!(next.children.contains_key("child"), listed);
            assert!(!next.listed_unloaded.contains_key("child"));
            let ended = next.receive(end).unwrap();
            assert_eq!(modes(&ended), (Some(Some("readOnly")), Some(None)));
            assert_eq!(told(&next), (Some("readOnly"), None));
            assert!(next.left_told.is_empty());
        }

        let (mut next, id) = looking_for_child(&left, listed);
        let failed = next.receive(unavailable(id)).unwrap();
        still_waiting(&next, &failed, &left);
        let active = next.receive(child_status("active")).unwrap();
        still_waiting(&next, &active, &left);
        let earlier = child_boundary(&mut next, "turn/completed", "earlier");
        still_waiting(&next, &earlier, &left);
        let started = next.receive(same_turn_started()).unwrap();
        still_waiting(&next, &started, &left);
        let ended = child_boundary(&mut next, "turn/completed", "child-turn");
        assert_eq!(modes(&ended), (Some(Some("readOnly")), Some(None)));

        let (mut next, id) = looking_for_child(&left, listed);
        next.receive(unavailable(id)).unwrap();
        let exited = next.settle_at_exit();
        assert_eq!(told(&next), (Some("readOnly"), None));
        assert!(exited.contains(&Event::LeftToDo(String::new())));
        assert!(next.left_told.is_empty());
    }
}

#[test]
fn a_reply_about_a_child_does_not_undo_live_activity() {
    let left = given_to_child();
    // An earlier completion wins even if the read still buffers it.
    for listed in [false, true] {
        let (mut next, id) = looking_for_child(&left, listed);
        let ended = child_boundary(&mut next, "turn/completed", "child-turn");
        assert_eq!(modes(&ended), (Some(Some("readOnly")), Some(None)));
        let failed = next.receive(unavailable(id)).unwrap();
        assert_eq!(modes(&failed), (None, None));
        assert_eq!(told(&next), (Some("readOnly"), None));
    }

    // A listing can predate a report even where no parser follows the child.
    for activity in [same_turn_started(), child_status("active")] {
        let (mut next, list) = looking_for_child(&left, false);
        next.receive(activity).unwrap();
        let empty = next
            .receive(json!({"id":list,"result":{"data":[],"nextCursor":null}}))
            .unwrap();
        still_waiting(&next, &empty, &left);
        assert!(!next.children.contains_key("child"));
        let ended = child_boundary(&mut next, "turn/completed", "child-turn");
        assert_eq!(modes(&ended), (Some(Some("readOnly")), Some(None)));
    }

    // The child's initial read predates the frames buffered behind it.
    for status in ["idle", "systemError"] {
        for running in [false, true] {
            let (mut next, id) = looking_for_child(&left, true);
            if running {
                next.receive(same_turn_started()).unwrap();
            }
            let read = next
                .receive(json!({"id":id,"result":{
                    "thread":{"id":"child","status":{"type":status}},
                    "initialTurnsPage":{"data":[],"nextCursor":null}
                }}))
                .unwrap();
            if running {
                still_waiting(&next, &read, &left);
            } else {
                assert_eq!(modes(&read), (Some(Some("readOnly")), Some(None)));
            }
        }
    }
}

#[test]
fn an_adopted_child_turn_clears_unconfirmed_access_when_it_ends() {
    let left = given_to_child();
    let (mut next, id) = looking_for_child(&left, true);
    next.receive(unavailable(id)).unwrap();
    // Simulate a promoted unloaded child whose turn was adopted before its
    // read failed and before `still_runs` reconciled `given`.
    next.children
        .get_mut("child")
        .unwrap()
        .adopt_turn("child-turn".into(), &mut Step::default());
    let ended = child_boundary(&mut next, "turn/completed", "child-turn");
    assert_eq!(modes(&ended), (Some(Some("readOnly")), Some(None)));
    assert_eq!(told(&next), (Some("readOnly"), None));
    assert!(next.left_told.is_empty());
}

#[test]
fn a_listing_can_report_a_running_child_without_authorizing_a_subscription() {
    let left = given_to_child();
    let (mut next, list) = looking_for_child(&left, false);
    let thread = json!({"id":"child","status":{"type":"active"},
        "source":{"subAgent":{"thread_spawn":{"parent_thread_id":"thread-exact"}}}});
    let page = next
        .receive(json!({"id":list,"result":{"data":[thread],"nextCursor":null}}))
        .unwrap();
    still_waiting(&next, &page, &left);
    assert!(!next.children.contains_key("child"));
    assert!(
        !page
            .writes
            .iter()
            .any(|request| request["method"] == "thread/resume")
    );
    let ended = next.receive(child_status("idle")).unwrap();
    assert_eq!(modes(&ended), (Some(Some("readOnly")), Some(None)));
}

#[test]
fn a_partial_listing_cannot_rule_out_the_child() {
    let left = given_to_child();
    for truncated in [false, true] {
        let (mut next, list) = looking_for_child(&left, false);
        let mut data = vec![json!({"id":"unrelated"}); 32];
        if truncated {
            data.push(active_child());
        }
        let page = next
            .receive(json!({"id":list,"result":{"data":data,"nextCursor":"more"}}))
            .unwrap();
        still_waiting(&next, &page, &left);
        let more = request_id(&page, "thread/list");
        let reply = if truncated {
            json!({"id":more,"result":{"data":[],"nextCursor":null}})
        } else {
            unavailable(more)
        };
        let step = next.receive(reply).unwrap();
        still_waiting(&next, &step, &left);
    }
}

#[test]
fn a_running_child_can_be_discovered_before_or_after_the_listing() {
    let left = given_to_child();
    let discovery =
        |metadata: Value| json!({"method":"thread/started","params":{"thread":metadata}});
    let (mut next, id) = looking_for_child(&left, true);
    next.receive(discovery(active_child())).unwrap();
    let failed = next.receive(unavailable(id)).unwrap();
    still_waiting(&next, &failed, &left);

    // The first mention of the thread may not even carry a status.
    for metadata in [
        active_child(),
        json!({"id":"child","parentThreadId":"thread-exact"}),
    ] {
        for read_first in [false, true] {
            let (mut next, list) = looking_for_child(&left, false);
            let started = next.receive(discovery(metadata.clone())).unwrap();
            let read = request_id(&started, "thread/resume");
            let listed = json!({"id":list,"result":{"data":[active_child()],"nextCursor":null}});
            let mut replies = [listed, unavailable(read)];
            if read_first {
                replies.reverse();
            }
            for reply in replies {
                let step = next.receive(reply).unwrap();
                still_waiting(&next, &step, &left);
            }
            let ended = next.receive(child_status("idle")).unwrap();
            assert_eq!(modes(&ended), (Some(Some("readOnly")), Some(None)));
        }
    }
}

#[test]
fn an_ended_process_leaves_other_obligations_but_no_granted_access() {
    let mut codex = adapter();
    let left = json!({"profile":{"id":"review"},"goal":null,"unarchive":true});
    let mut with_access = left.clone();
    with_access["given"] = json!([{"threadId":"child","turnId":"child-turn"}]);
    codex.take_over(&with_access.to_string());
    codex.ready = false;
    assert!(
        codex
            .settle_at_exit()
            .contains(&Event::LeftToDo(left.to_string()))
    );
    assert_eq!(codex.left_told, left.to_string());
    assert!(codex.settle_at_exit().is_empty());
}

#[test]
fn a_subagent_is_answered_for_only_in_the_mode_of_the_turn() {
    for (mode, answers) in [
        (Some("readOnly"), true),
        (Some("untrusted/read-only"), false),
        (Some("workspaceWrite"), false),
        (None, false),
    ] {
        let mut codex = asking();
        subagent(&mut codex, mode);
        pick(&mut codex, "yolo");
        let step = command(
            &mut codex,
            json!({"threadId":"child","turnId":"child-turn"}),
        );
        assert_eq!(answered(&step).is_some(), answers, "{mode:?}");
        // Its earlier turn, and an agent nobody here knows.
        for (thread, turn) in [("child", "child-turn-0"), ("stranger", "child-turn")] {
            let step = command(&mut codex, json!({"threadId":thread,"turnId":turn}));
            assert_eq!(answered(&step), None);
        }
    }
}

#[test]
fn workspace_write_allows_changes_in_the_folder_alone() {
    let folder = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = folder.path();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(root.join("src/there"), "").unwrap();
    std::os::unix::fs::symlink(outside.path(), root.join("leads-out")).unwrap();
    std::os::unix::fs::symlink(outside.path().join("file"), root.join("src/link")).unwrap();
    let within = |codex: &mut Codex| {
        codex.cwd = root.to_owned();
        pick(codex, "workspaceWrite");
    };
    let asks = |path: &Path| {
        let mut codex = asking();
        within(&mut codex);
        change(&mut codex, path, json!({}))
    };
    for path in ["new", "src/there", "src/deep/er/new"] {
        allowed(&asks(&root.join(path)));
    }
    for path in [
        "leads-out/new",
        "src/link",
        "src/../../new",
        "src",
        ".git/config",
        "src/.Codex/new",
        ".agents/new",
    ] {
        shown(&asks(&root.join(path)));
    }
    shown(&asks(&outside.path().join("new")));
    shown(&asks(Path::new("src/there")));

    // What a command does can't be told, and a folder stays granted.
    let mut codex = asking();
    within(&mut codex);
    shown(&command(&mut codex, json!({})));
    shown(&change(
        &mut codex,
        &root.join("new"),
        json!({"grantRoot":root}),
    ));
    // A turn that writes there itself could make a link after the look.
    let mut codex = working("untrusted/workspace-write");
    within(&mut codex);
    shown(&change(&mut codex, &root.join("new"), json!({})));
}

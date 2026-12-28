use super::super::tests::adapter;
use super::super::*;
use crate::chat::protocol::StoppedContinuity;

const PROFILE: &str = "mine";

/// A thread in full access, in an account whose `config/read` said `config`.
fn full_access(config: Value) -> Codex {
    let mut codex = adapter();
    // The end of a turn asks for one of its own accord.
    codex.predictions_unsupported = true;
    codex.confirmed_policy.config_read(&config, false);
    report(&mut codex, "never", "dangerFullAccess", None);
    codex.confirmed_policy.attached(&json!({
        "approvalPolicy":"never","sandbox":{"type":"dangerFullAccess"},
        "activePermissionProfile":null}));
    assert_eq!(codex.permission_mode.as_deref(), Some("yolo"));
    codex
}

fn with_profile() -> Codex {
    full_access(json!({"config":{"default_permissions":PROFILE}}))
}

fn report(codex: &mut Codex, approval: &str, sandbox: &str, profile: Option<&str>) -> Step {
    codex
        .receive(
            json!({"method":"thread/settings/updated","params":{"threadId":"thread-exact",
            "threadSettings":{"approvalPolicy":approval,"sandboxPolicy":{"type":sandbox},
                "activePermissionProfile":profile.map(|id| json!({"id":id,"extends":":workspace"}))}}}),
        )
        .unwrap()
}

fn choose(codex: &mut Codex, mode: &str) -> Step {
    codex
        .command(Command::SetPermissionMode { mode: mode.into() })
        .unwrap()
}

fn answer(codex: &mut Codex, request: &Value) -> Step {
    codex
        .receive(json!({"id":request["id"],"result":{}}))
        .unwrap()
}

fn refuse(codex: &mut Codex, request: &Value, code: i64, message: &str) -> Step {
    codex
        .receive(json!({"id":request["id"],"error":{"code":code,"message":message}}))
        .unwrap()
}

fn prompt(codex: &mut Codex) -> Result<Step, String> {
    codex.command(Command::Prompt {
        text: "Go on".into(),
        attachments: Vec::new(),
        mode: PromptMode::Send,
    })
}

fn sent(step: &Step) -> Vec<&str> {
    step.writes
        .iter()
        .filter_map(|frame| frame["method"].as_str())
        .collect()
}

fn told_modes(step: &Step) -> Vec<Option<&str>> {
    step.events
        .iter()
        .filter_map(|event| match event {
            Event::PermissionMode(mode) => Some(mode.as_deref()),
            _ => None,
        })
        .collect()
}

fn last_error(step: &Step) -> &str {
    step.events
        .iter()
        .rev()
        .find_map(|event| match event {
            Event::Error {
                message,
                fatal: false,
            } => Some(message.as_str()),
            _ => None,
        })
        .expect("the person is told")
}

/// What `step` tells the person in rows of the conversation.
fn rows(step: &Step) -> Vec<&str> {
    step.events
        .iter()
        .filter_map(|event| match event {
            Event::Item(Item {
                content: ItemContent::Text { text, .. },
                ..
            }) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn overdue(codex: &mut Codex) -> Step {
    let at = codex.outcome_deadline().expect("it waits only so long");
    assert!(codex.expire_outcome(at - MODE_REPORT_WAIT / 2).is_none());
    codex.expire_outcome(at).expect("it is given up")
}

/// Brings `codex` to where Codex has taken the profile. Gives the request for
/// `mode`.
fn past_the_profile(codex: &mut Codex, mode: &str) -> Value {
    let named = choose(codex, mode);
    answer(codex, &named.writes[0]);
    report(codex, "on-request", "workspaceWrite", Some(PROFILE)).writes[0].clone()
}

#[test]
fn leaving_full_access_goes_by_way_of_the_persons_own_profile() {
    let mut codex = with_profile();
    let named = choose(&mut codex, "readOnly");
    assert_eq!(sent(&named), ["thread/settings/update"]);
    assert_eq!(
        named.writes[0]["params"],
        json!({"threadId":"thread-exact","approvalPolicy":"on-request","permissions":PROFILE})
    );
    assert!(codex.mode_pending());
    assert!(answer(&mut codex, &named.writes[0]).writes.is_empty());

    // The profile's own mode is wider than the one chosen, and isn't told.
    let taken = report(&mut codex, "on-request", "workspaceWrite", Some(PROFILE));
    assert!(told_modes(&taken).is_empty());
    assert_eq!(codex.permission_mode.as_deref(), Some("yolo"));
    assert!(codex.mode_pending());
    assert!(matches!(
        codex.stopped_continuity(),
        StoppedContinuity::None
    ));
    assert_eq!(
        taken.writes[0]["params"],
        json!({"threadId":"thread-exact","approvalPolicy":"on-request",
            "sandboxPolicy":{"type":"readOnly"}})
    );
    answer(&mut codex, &taken.writes[0]);
    let there = report(&mut codex, "on-request", "readOnly", None);
    assert_eq!(told_modes(&there), [Some("readOnly")]);
    assert!(!codex.mode_pending());

    // Between narrower modes one update keeps what the profile denies.
    let next = choose(&mut codex, "workspaceWrite");
    assert_eq!(
        next.writes[0]["params"]["sandboxPolicy"]["type"],
        "workspaceWrite"
    );
}

#[test]
fn an_account_without_a_profile_sees_one_update() {
    for config in [
        json!({"config":{}}),
        json!({"config":{"default_permissions":":workspace"}}),
    ] {
        let mut codex = full_access(config);
        let step = choose(&mut codex, "workspaceWrite");
        assert_eq!(step.writes.len(), 1);
        assert_eq!(
            step.writes[0]["params"],
            json!({"threadId":"thread-exact","approvalPolicy":"on-request",
                "sandboxPolicy":{"type":"workspaceWrite"}})
        );
        // What is sent right after goes out once Codex has taken it.
        assert!(prompt(&mut codex).unwrap().writes.is_empty());
        let taken = answer(&mut codex, &step.writes[0]);
        assert_eq!(sent(&taken), ["turn/start"]);
    }
}

#[test]
fn a_message_comes_back_where_codex_does_not_take_a_narrower_mode() {
    for refused in [true, false] {
        let mut codex = full_access(json!({"config":{}}));
        let asked = choose(&mut codex, "readOnly");
        assert!(prompt(&mut codex).unwrap().writes.is_empty());
        let step = if refused {
            refuse(&mut codex, &asked.writes[0], -32600, "no")
        } else {
            overdue(&mut codex)
        };
        assert!(sent(&step).is_empty());
        assert!(step.events.iter().any(
            |event| matches!(event, Event::Error { message, .. } if message.contains("wasn't sent"))
        ));
        assert!(!codex.activity.is_busy());
        assert_eq!(codex.permission_mode.as_deref(), Some("yolo"));
        // Sent again, it goes out in the mode the chat shows.
        assert_eq!(sent(&prompt(&mut codex).unwrap()), ["turn/start"]);
    }
}

fn errors(step: &Step) -> usize {
    step.events
        .iter()
        .filter(|event| matches!(event, Event::Error { .. }))
        .count()
}

/// `step` asks for `mode` by itself. Codex takes it, which gives what the
/// person is told.
fn set_alone(codex: &mut Codex, step: &Step, mode: &str) -> String {
    let (approval, sandbox) = permission_settings(mode).unwrap();
    let request = step
        .writes
        .iter()
        .find(|frame| frame["params"].get("sandboxPolicy").is_some())
        .expect("the mode goes by itself");
    assert_eq!(
        request["params"],
        json!({"threadId":"thread-exact","approvalPolicy":approval,
            "sandboxPolicy":{"type":sandbox}})
    );
    assert_eq!(errors(step), 0, "told once Codex has taken it");
    let taken = answer(codex, request);
    assert_eq!(errors(&taken), 1);
    assert!(crate::chat::failure::is_notice(last_error(&taken)));
    let there = report(codex, approval, sandbox, None);
    assert_eq!(errors(&there), 0);
    // While a goal could begin a turn, only once none has for a moment.
    if let Some(at) = codex.quiet_deadline() {
        assert!(codex.mode_pending());
        codex.expire_outcome(at).expect("the mode is in force");
    }
    assert_eq!(codex.permission_mode.as_deref(), Some(mode));
    assert!(!codex.mode_pending());
    last_error(&taken).to_owned()
}

#[test]
fn a_mode_is_set_without_a_profile_codex_does_not_confirm() {
    // Answered, but never reported.
    let mut codex = with_profile();
    let named = choose(&mut codex, "workspaceWrite");
    answer(&mut codex, &named.writes[0]);
    let alone = overdue(&mut codex);
    assert!(set_alone(&mut codex, &alone, "workspaceWrite").contains("“mine”"));

    // Choosing the mode shown tries the profile again, and tells again.
    let named = choose(&mut codex, "workspaceWrite");
    assert_eq!(named.writes[0]["params"]["permissions"], PROFILE);
    let alone = overdue(&mut codex);
    set_alone(&mut codex, &alone, "workspaceWrite");
    let named = choose(&mut codex, "workspaceWrite");
    answer(&mut codex, &named.writes[0]);
    let taken = report(&mut codex, "never", "readOnly", Some(PROFILE));
    let there = answer(&mut codex, &taken.writes[0]);
    assert_eq!(errors(&there), 0);
    report(&mut codex, "on-request", "workspaceWrite", None);
    // With the profile there, the mode is nothing to set again.
    assert!(choose(&mut codex, "workspaceWrite").writes.is_empty());

    // Reported in another mode without the profile.
    let mut codex = with_profile();
    choose(&mut codex, "readOnly");
    let other = report(&mut codex, "on-request", "workspaceWrite", None);
    assert!(told_modes(&other).is_empty(), "it isn't the mode chosen");
    assert!(set_alone(&mut codex, &other, "readOnly").contains("“mine”"));
}

#[test]
fn a_mode_given_again_before_its_report_is_told_of_once() {
    let mut codex = with_profile();
    let named = choose(&mut codex, "readOnly");
    let alone = refuse(&mut codex, &named.writes[0], -32600, "no");
    assert_eq!(errors(&answer(&mut codex, &alone.writes[0])), 1);
    // Codex never reported it, so it is given again.
    codex.mode_unreported = codex
        .mode_unreported
        .take()
        .map(|(mode, taken)| (mode, taken - MODE_REPORT_WAIT));
    let read = choose(&mut codex, "readOnly");
    assert_eq!(sent(&read), ["config/read"]);
    let alone = refuse(&mut codex, &read.writes[0], -32603, "no");
    assert_eq!(sent(&alone), ["thread/settings/update"]);
    assert_eq!(errors(&alone), 0);
    assert_eq!(errors(&answer(&mut codex, &alone.writes[0])), 0);
}

#[test]
fn a_profile_codex_refuses_is_looked_up_again_for_the_next_choice() {
    let mut codex = with_profile();
    let named = choose(&mut codex, "workspaceWrite");
    let refused = refuse(
        &mut codex,
        &named.writes[0],
        -32600,
        "undefined profile `mine`.",
    );
    assert!(
        set_alone(&mut codex, &refused, "workspaceWrite").contains("(undefined profile `mine`)")
    );

    // The person has taken it out of the configuration since.
    let read = choose(&mut codex, "workspaceWrite");
    assert_eq!(sent(&read), ["config/read"]);
    let step = codex
        .receive(json!({"id":read.writes[0]["id"],"result":{"config":{}}}))
        .unwrap();
    assert_eq!(
        step.writes[0]["params"]["sandboxPolicy"]["type"],
        "workspaceWrite"
    );
    assert_eq!(errors(&answer(&mut codex, &step.writes[0])), 0);
}

#[test]
fn a_mode_is_set_without_a_config_that_cannot_be_read() {
    for unread in [
        json!({"result":{}}),
        json!({"error":{"code":-32603,"message":"no"}}),
    ] {
        let mut codex = full_access(json!({}));
        let read = choose(&mut codex, "workspaceWrite");
        assert_eq!(sent(&read), ["config/read"]);
        let mut frame = unread.clone();
        frame["id"] = read.writes[0]["id"].clone();
        let alone = codex.receive(frame).unwrap();
        assert!(
            set_alone(&mut codex, &alone, "workspaceWrite").contains("didn't say whether"),
            "{unread}"
        );
        // It is read again for the next choice.
        assert_eq!(sent(&choose(&mut codex, "workspaceWrite")), ["config/read"]);
    }
    // Never answered.
    let mut codex = full_access(json!({}));
    choose(&mut codex, "readOnly");
    let alone = overdue(&mut codex);
    set_alone(&mut codex, &alone, "readOnly");
    // A version without the read has no such profiles either.
    let mut codex = full_access(json!({}));
    let read = choose(&mut codex, "workspaceWrite");
    let step = refuse(&mut codex, &read.writes[0], -32601, "no such method");
    assert_eq!(sent(&step), ["thread/settings/update"]);
    assert_eq!(errors(&answer(&mut codex, &step.writes[0])), 0);
}

#[test]
fn nothing_begins_a_turn_before_the_mode_is_there() {
    let mut codex = with_profile();
    let named = choose(&mut codex, "readOnly");
    assert!(prompt(&mut codex).unwrap().writes.is_empty());
    // Only one waits at a time.
    assert!(prompt(&mut codex).is_err());
    answer(&mut codex, &named.writes[0]);
    let taken = report(&mut codex, "on-request", "workspaceWrite", Some(PROFILE));
    assert_eq!(sent(&taken), ["thread/settings/update"]);
    let released = answer(&mut codex, &taken.writes[0]);
    assert_eq!(sent(&released), ["turn/start"]);

    // One of Codex's own queue, and a correlated run.
    let mut codex = with_profile();
    codex.queue_available = true;
    let mode = past_the_profile(&mut codex, "readOnly");
    let start = codex
        .command(Command::StartQueued {
            id: "queued".into(),
        })
        .unwrap();
    assert!(start.writes.is_empty());
    assert_eq!(sent(&answer(&mut codex, &mode)), ["thread/queue/start"]);

    let mut codex = with_profile();
    let mode = past_the_profile(&mut codex, "readOnly");
    let run = codex
        .command_for_run(
            crate::model::RunId::new(),
            Command::Prompt {
                text: "Go on".into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            },
        )
        .unwrap();
    assert!(run.writes.is_empty());
    assert_eq!(sent(&answer(&mut codex, &mode)), ["turn/start"]);
}

#[test]
fn what_waited_for_a_mode_that_never_came_is_refused() {
    // Without the profile, it begins only once the mode is there.
    let mut codex = with_profile();
    choose(&mut codex, "readOnly");
    prompt(&mut codex).unwrap();
    let alone = overdue(&mut codex);
    assert_eq!(sent(&alone), ["thread/settings/update"]);
    let released = answer(&mut codex, &alone.writes[0]);
    assert_eq!(sent(&released), ["turn/start"]);
    assert_eq!(errors(&released), 1);

    // Codex never answers for the mode either.
    let mut codex = with_profile();
    choose(&mut codex, "readOnly");
    prompt(&mut codex).unwrap();
    overdue(&mut codex);
    let given_up = overdue(&mut codex);
    assert!(!sent(&given_up).contains(&"turn/start"));
    assert!(!codex.activity.is_busy());
    assert!(given_up.events.iter().any(
        |event| matches!(event, Event::Error { message, .. } if message.contains("wasn't sent"))
    ));

    // Codex took the profile and refused the mode.
    let mut codex = with_profile();
    let mode = past_the_profile(&mut codex, "readOnly");
    prompt(&mut codex).unwrap();
    let refused = refuse(&mut codex, &mode, -32600, "no");
    assert!(!sent(&refused).contains(&"turn/start"));
    assert_eq!(told_modes(&refused), [None]);
    assert!(last_error(&refused).ends_with("no"));
}

/// What shows counts as chosen, so the profile's own mode never does.
#[test]
fn a_thread_left_in_the_profiles_own_mode_shows_none_and_starts_nothing() {
    let left = || {
        let mut codex = with_profile();
        let mode = past_the_profile(&mut codex, "readOnly");
        assert_eq!(told_modes(&refuse(&mut codex, &mode, -32600, "no")), [None]);
        codex
    };
    let mut codex = left();
    // Another setting changes meanwhile.
    let other = report(&mut codex, "on-request", "workspaceWrite", Some(PROFILE));
    assert!(told_modes(&other).iter().all(Option::is_none));
    assert_eq!(codex.permission_mode, None);
    codex.queue_available = true;
    for begins in [
        Command::Prompt {
            text: "Go on".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        },
        Command::StartQueued {
            id: "queued".into(),
        },
        Command::Slash {
            command: "/goal resume".into(),
        },
    ] {
        let refused = codex.command(begins).err();
        assert_eq!(refused.as_deref(), Some(super::NO_MODE));
    }
    assert!(!codex.activity.is_busy());

    // Any mode it takes lets it go on, by itself or with a message behind it.
    for (mode, approval, sandbox) in [
        ("readOnly", "on-request", "readOnly"),
        ("workspaceWrite", "on-request", "workspaceWrite"),
        ("yolo", "never", "dangerFullAccess"),
    ] {
        let mut codex = left();
        let again = choose(&mut codex, mode);
        assert_eq!(again.writes.len(), 1);
        assert_eq!(again.writes[0]["params"]["sandboxPolicy"]["type"], sandbox);
        assert!(prompt(&mut codex).unwrap().writes.is_empty());
        let released = answer(&mut codex, &again.writes[0]);
        assert_eq!(sent(&released), ["turn/start"]);
        let there = report(&mut codex, approval, sandbox, None);
        assert_eq!(told_modes(&there), [Some(mode)]);
    }

    // Refused once more, what waited isn't sent either.
    let mut codex = left();
    let again = choose(&mut codex, "readOnly");
    prompt(&mut codex).unwrap();
    let refused = refuse(&mut codex, &again.writes[0], -32600, "no");
    assert!(!sent(&refused).contains(&"turn/start"));
    assert!(prompt(&mut codex).is_err());
}

/// Codex takes requests in order, so a message goes right behind the mode.
#[test]
fn a_message_goes_out_between_the_mode_and_its_report() {
    let mut codex = with_profile();
    let mode = past_the_profile(&mut codex, "readOnly");
    assert!(sent(&answer(&mut codex, &mode)).is_empty());
    assert_eq!(sent(&prompt(&mut codex).unwrap()), ["turn/start"]);
}

/// cagents gives the mode again while it isn't there. That takes up the change
/// under way, and gives it no more time.
#[test]
fn a_mode_given_again_does_not_put_off_the_end_of_its_change() {
    let mut codex = with_profile();
    choose(&mut codex, "readOnly");
    let ends = codex.outcome_deadline();
    assert!(choose(&mut codex, "readOnly").writes.is_empty());
    assert_eq!(codex.outcome_deadline(), ends);
    assert!(!sent(&overdue(&mut codex)).is_empty());
}

#[test]
fn the_last_of_two_choices_counts() {
    let mut codex = with_profile();
    let named = choose(&mut codex, "workspaceWrite");
    assert!(choose(&mut codex, "readOnly").writes.is_empty());
    answer(&mut codex, &named.writes[0]);
    let taken = report(&mut codex, "on-request", "workspaceWrite", Some(PROFILE));
    assert_eq!(
        taken.writes[0]["params"]["sandboxPolicy"]["type"],
        "readOnly"
    );
    // Full access, chosen and left before Codex took it.
    let mut codex = adapter();
    codex
        .confirmed_policy
        .config_read(&json!({"config":{"default_permissions":PROFILE}}), false);
    codex.confirmed_policy.attached(&json!({
        "approvalPolicy":"on-request","sandbox":{"type":"workspaceWrite"},
        "activePermissionProfile":{"id":PROFILE,"extends":":workspace"}}));
    let away = choose(&mut codex, "yolo");
    assert!(choose(&mut codex, "readOnly").writes.is_empty());
    answer(&mut codex, &away.writes[0]);
    let named = report(&mut codex, "never", "dangerFullAccess", None);
    assert_eq!(named.writes[0]["params"]["permissions"], PROFILE);
}

/// Another thread launched in the mode shown would allow what such a profile
/// denies, so it has to be known that there is none, nor was.
#[test]
fn the_mode_tells_all_only_where_no_profile_is_known_to_be_the_persons_own() {
    let none = || json!({"config":{}});
    let opened = |config: Option<Value>, profile: Value| {
        let mut codex = adapter();
        assert!(!codex.mode_tells_all(), "it isn't opened yet");
        if let Some(config) = config {
            codex.confirmed_policy.config_read(&config, false);
        }
        codex.confirmed_policy.attached(&json!({
            "approvalPolicy":"on-request","sandbox":{"type":"workspaceWrite"},
            "activePermissionProfile":profile}));
        codex
    };
    assert!(opened(Some(none()), Value::Null).mode_tells_all());
    assert!(opened(Some(none()), json!({"id":":workspace"})).mode_tells_all());
    let selected = json!({"config":{"default_permissions":PROFILE}});
    assert!(!opened(Some(selected), Value::Null).mode_tells_all());
    let built_in = json!({"config":{"default_permissions":":workspace"}});
    assert!(opened(Some(built_in), Value::Null).mode_tells_all());

    // The configuration isn't read, then can't be, then has no profiles.
    let mut unread = opened(None, Value::Null);
    assert!(!unread.mode_tells_all());
    unread
        .confirmed_policy
        .config_unread(&json!({"code":-32603}));
    assert!(!unread.mode_tells_all());
    unread
        .confirmed_policy
        .config_unread(&json!({"code":-32601}));
    assert!(unread.mode_tells_all());

    // It has one now, and still denies what that did after a change of mode.
    let mut own = opened(Some(none()), json!({"id":PROFILE}));
    assert!(!own.mode_tells_all());
    report(&mut own, "on-request", "readOnly", None);
    assert!(!own.mode_tells_all());

    // The process before left one for this one to put back.
    let mut owed = opened(Some(none()), Value::Null);
    owed.confirmed_policy.owe_profile(None);
    assert!(!owed.mode_tells_all());
}

fn goal(codex: &mut Codex, status: &str) -> Step {
    codex
        .receive(
            json!({"method":"thread/goal/updated","params":{"threadId":"thread-exact",
            "turnId":null,"goal":{"threadId":"thread-exact","objective":"Fix the build",
                "status":status,"createdAt":7}}}),
        )
        .unwrap()
}

/// Codex pauses the goal as `step` asks.
fn goal_paused(codex: &mut Codex, step: &Step) -> Step {
    assert_eq!(sent(step), ["thread/goal/set"]);
    assert_eq!(step.writes[0]["params"]["status"], "paused");
    codex
        .receive(
            json!({"id":step.writes[0]["id"],"result":{"goal":{"threadId":"thread-exact",
            "objective":"Fix the build","status":"paused","createdAt":7}}}),
        )
        .unwrap()
}

#[test]
fn a_goal_under_way_rests_for_the_profile() {
    let mut codex = with_profile();
    goal(&mut codex, "active");
    let pause = choose(&mut codex, "readOnly");
    let named = goal_paused(&mut codex, &pause);
    assert_eq!(named.writes[0]["params"]["permissions"], PROFILE);
    answer(&mut codex, &named.writes[0]);
    let taken = report(&mut codex, "on-request", "workspaceWrite", Some(PROFILE));
    assert_eq!(sent(&taken), ["thread/settings/update"]);
    answer(&mut codex, &taken.writes[0]);
    assert!(sent(&report(&mut codex, "on-request", "readOnly", None)).is_empty());
    let at = codex.quiet_deadline().expect("a turn could still show");
    let there = codex.expire_outcome(at).unwrap();
    assert_eq!(told_modes(&there), [Some("readOnly")]);
    assert_eq!(sent(&there), ["thread/goal/set"]);
    assert_eq!(there.writes[0]["params"]["status"], "active");

    // Codex refuses to pause it.
    let mut codex = with_profile();
    goal(&mut codex, "active");
    let pause = choose(&mut codex, "readOnly");
    let alone = refuse(&mut codex, &pause.writes[0], -32600, "no");
    assert!(set_alone(&mut codex, &alone, "readOnly").contains("/goal pause"));
    goal(&mut codex, "paused");
    let named = choose(&mut codex, "readOnly");
    assert_eq!(named.writes[0]["params"]["permissions"], PROFILE);

    // One resumed meanwhile starts in the mode chosen.
    let resumed = codex.command(Command::Slash {
        command: "/goal resume".into(),
    });
    assert!(resumed.unwrap().writes.is_empty());
    answer(&mut codex, &named.writes[0]);
    let taken = report(&mut codex, "on-request", "workspaceWrite", Some(PROFILE));
    assert_eq!(sent(&taken), ["thread/settings/update"]);
    let released = answer(&mut codex, &taken.writes[0]);
    assert_eq!(sent(&released), ["thread/goal/set"]);
}

/// Codex answers a stop's pause before it reports the goal paused.
#[test]
fn a_mode_chosen_as_a_goal_stops_waits_for_the_stop() {
    let stopping = || {
        let mut codex = with_profile();
        goal(&mut codex, "active");
        let stop = codex.interrupt_by_reader().unwrap();
        assert_eq!(sent(&stop), ["thread/goal/set"]);
        assert!(choose(&mut codex, "readOnly").writes.is_empty());
        (codex, stop)
    };
    let (mut codex, stop) = stopping();
    assert!(!sent(&answer(&mut codex, &stop.writes[0])).contains(&"thread/settings/update"));
    let paused = goal(&mut codex, "paused");
    assert_eq!(paused.writes[0]["params"]["permissions"], PROFILE);

    // Codex refuses to pause the goal.
    let (mut codex, stop) = stopping();
    let pause = refuse(&mut codex, &stop.writes[0], -32600, "no");
    assert_eq!(sent(&pause), ["thread/goal/set"]);
    let alone = refuse(&mut codex, &pause.writes[0], -32600, "no");
    assert!(set_alone(&mut codex, &alone, "readOnly").contains("/goal pause"));

    // Codex never answers the stop, and neither waits for the other for good.
    let (mut codex, _) = stopping();
    let alone = overdue(&mut codex);
    set_alone(&mut codex, &alone, "readOnly");
    assert!(codex.stop_unconfirmed(), "the stop still holds by itself");
    overdue(&mut codex);
    assert!(!codex.stop_unconfirmed());
    assert!(codex.outcome_deadline().is_none());
}

#[test]
fn a_stop_ends_a_goal_that_was_kept_back() {
    let mut codex = with_profile();
    goal(&mut codex, "paused");
    let mode = past_the_profile(&mut codex, "readOnly");
    let resumed = codex.command(Command::Slash {
        command: "/goal resume".into(),
    });
    assert!(resumed.unwrap().writes.is_empty());
    let stopped = codex.interrupt_by_reader().unwrap();
    assert!(stopped.writes.is_empty());
    assert!(matches!(
        stopped.prompt_acknowledgement,
        Some(PromptAcknowledgement::Settled { result: Err(_), .. })
    ));
    assert!(answer(&mut codex, &mode).writes.is_empty());
}

/// It would set the goal going, or else send its text as a message.
#[test]
fn a_stop_ends_what_was_kept_back_for_a_goal_past_its_usage_limit() {
    let mut codex = with_profile();
    goal(&mut codex, "usageLimited");
    let mode = past_the_profile(&mut codex, "readOnly");
    let goes_on = codex.command(Command::Prompt {
        text: crate::chat::CONTINUE_PAST_LIMIT.into(),
        attachments: Vec::new(),
        mode: PromptMode::Send,
    });
    assert!(goes_on.unwrap().writes.is_empty());
    let stopped = codex.interrupt_by_reader().unwrap();
    assert!(stopped.writes.is_empty());
    assert!(answer(&mut codex, &mode).writes.is_empty());
}

fn go_on_past_the_limit(codex: &mut Codex) -> Step {
    codex
        .command(Command::Prompt {
            text: crate::chat::CONTINUE_PAST_LIMIT.into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        })
        .unwrap()
}

/// A narrower mode is asked for by itself, and a goal past its usage limit
/// waits for that. Gives the request.
fn goal_waits_for_a_narrower_mode() -> (Codex, Value) {
    let mut codex = with_profile();
    goal(&mut codex, "usageLimited");
    choose(&mut codex, "readOnly");
    assert!(go_on_past_the_limit(&mut codex).writes.is_empty());
    let alone = overdue(&mut codex);
    assert_eq!(sent(&alone), ["thread/settings/update"]);
    assert!(codex.holds_a_goal());
    (codex, alone.writes[0].clone())
}

/// Neither the goal nor the text for it began anything, and the person is told.
fn goal_stayed_stopped(codex: &Codex, step: &Step) {
    assert!(sent(step).is_empty());
    assert_eq!(
        rows(step),
        [
            "Codex didn't take the new permission mode, so the goal is paused. Send /goal resume to go on with it in the mode this chat has."
        ]
    );
    assert!(!codex.goal_goes_on(false));
    assert!(!codex.activity.is_busy());
    assert_eq!(codex.permission_mode.as_deref(), Some("yolo"));
}

#[test]
fn a_goal_past_its_usage_limit_stays_stopped_where_codex_refuses_a_narrower_mode() {
    let (mut codex, mode) = goal_waits_for_a_narrower_mode();
    let refused = refuse(&mut codex, &mode, -32600, "no");
    goal_stayed_stopped(&codex, &refused);
    let resumed = codex
        .command(Command::Slash {
            command: "/goal resume".into(),
        })
        .unwrap();
    assert_eq!(sent(&resumed), ["thread/goal/set"]);
    assert_eq!(resumed.writes[0]["params"]["status"], "active");
}

#[test]
fn a_goal_past_its_usage_limit_stays_stopped_without_a_profile_too() {
    let mut codex = full_access(json!({"config":{}}));
    goal(&mut codex, "usageLimited");
    let asked = choose(&mut codex, "readOnly");
    assert!(go_on_past_the_limit(&mut codex).writes.is_empty());
    let refused = refuse(&mut codex, &asked.writes[0], -32600, "no");
    goal_stayed_stopped(&codex, &refused);
}

#[test]
fn a_goal_past_its_usage_limit_stays_stopped_where_codex_says_nothing_of_a_narrower_mode() {
    let (mut codex, _) = goal_waits_for_a_narrower_mode();
    let given_up = overdue(&mut codex);
    goal_stayed_stopped(&codex, &given_up);
    assert_eq!(sent(&prompt(&mut codex).unwrap()), ["turn/start"]);
}

/// Its thread was opened in another mode than it had, so there is none it could
/// go on in.
#[test]
fn a_goal_past_its_usage_limit_stays_stopped_where_an_opened_chat_does_not_get_its_mode() {
    let mut codex = full_access(json!({"config":{}}));
    goal(&mut codex, "usageLimited");
    codex.unconfirmed = Some("Codex has this chat open with other permissions than it had.".into());
    let mode = choose(&mut codex, "readOnly").writes[0].clone();
    assert!(go_on_past_the_limit(&mut codex).writes.is_empty());
    assert!(codex.holds_a_goal());
    let refused = refuse(&mut codex, &mode, -32600, "no");
    assert!(sent(&refused).is_empty());
    assert!(rows(&refused).contains(
        &"Codex didn't take the new permission mode, so the goal is paused. Choose a permission mode, then send /goal resume to go on with it."
    ));
    assert!(!codex.goal_goes_on(false));
    assert!(!codex.activity.is_busy());
    assert!(prompt(&mut codex).is_err());
}

#[test]
fn a_goal_past_its_usage_limit_goes_on_where_codex_refuses_a_wider_mode() {
    let mut codex = with_profile();
    turn(&mut codex, "running", "turn/started", "inProgress");
    let first = choose(&mut codex, "readOnly");
    answer(&mut codex, &first.writes[0]);
    report(&mut codex, "on-request", "readOnly", None);
    let wider = choose(&mut codex, "workspaceWrite");
    goal(&mut codex, "usageLimited");
    turn(&mut codex, "running", "turn/completed", "completed");
    assert!(go_on_past_the_limit(&mut codex).writes.is_empty());
    let mut step = refuse(&mut codex, &wider.writes[0], -32600, "no");
    while !step
        .writes
        .iter()
        .any(|frame| frame["params"]["permissions"] == PROFILE)
    {
        assert!(sent(&step).is_empty());
        let at = codex.outcome_deadline().expect("it waits only so long");
        step = codex.expire_outcome(at).unwrap();
    }
    assert!(codex.holds_a_goal());
    by_way_of_the_profile(&mut codex, &step, "readOnly");
    // It went to Codex, which is still to answer.
    assert!(!codex.holds_a_goal());
    assert!(codex.goal_goes_on(false));
}

/// "Deny and stop the turn" is a stop too.
#[test]
fn a_stop_chosen_on_an_approval_ends_a_goal_that_was_kept_back() {
    let mut codex = with_profile();
    goal(&mut codex, "paused");
    let mode = past_the_profile(&mut codex, "readOnly");
    let resumed = codex.command(Command::Slash {
        command: "/goal resume".into(),
    });
    assert!(resumed.unwrap().writes.is_empty());
    // Codex began one by itself before it took the mode.
    codex
        .receive(
            json!({"method":"turn/started","params":{"threadId":"thread-exact",
            "turn":{"id":"one","status":"inProgress","items":[]}}}),
        )
        .unwrap();
    codex
        .receive(
            json!({"id":7,"method":"item/commandExecution/requestApproval",
            "params":{"threadId":"thread-exact","turnId":"one","itemId":"tool",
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
    assert!(matches!(
        stopped.prompt_acknowledgement,
        Some(PromptAcknowledgement::Settled { result: Err(_), .. })
    ));
    assert!(answer(&mut codex, &mode).writes.is_empty());
}

#[test]
fn a_stop_drops_a_message_that_was_kept_back() {
    let mut codex = with_profile();
    let mode = past_the_profile(&mut codex, "readOnly");
    prompt(&mut codex).unwrap();
    let stopped = codex.interrupt_by_reader().unwrap();
    assert!(!sent(&stopped).contains(&"turn/start"));
    // Which gives the message back, as for any that got no turn.
    assert_eq!(codex.held_stop(), HeldStop::Dropped);
    assert!(!codex.activity.is_busy());
    assert!(!sent(&answer(&mut codex, &mode)).contains(&"turn/start"));

    // One of Codex's own queue stays there.
    let mut codex = with_profile();
    codex.queue_available = true;
    let mode = past_the_profile(&mut codex, "readOnly");
    codex
        .command(Command::StartQueued {
            id: "queued".into(),
        })
        .unwrap();
    codex.interrupt_by_reader().unwrap();
    assert!(!sent(&answer(&mut codex, &mode)).contains(&"thread/queue/start"));
}

/// Asking again would only make it wait for longer.
#[test]
fn a_mode_chosen_again_while_codex_already_has_it_is_not_sent_again() {
    let mut codex = with_profile();
    goal(&mut codex, "active");
    let pause = choose(&mut codex, "readOnly");
    let alone = refuse(&mut codex, &pause.writes[0], -32600, "no");
    answer(&mut codex, &alone.writes[0]);
    let turn = |boundary: &str, status: &str| {
        json!({"method":boundary,"params":{
            "threadId":"thread-exact","turn":{"id":"late","status":status,"items":[]}}})
    };
    codex.receive(turn("turn/started", "inProgress")).unwrap();
    report(&mut codex, "on-request", "readOnly", None);
    codex.receive(turn("turn/completed", "completed")).unwrap();
    assert!(codex.mode_settles());
    let shows = codex.quiet_deadline();
    assert!(shows.is_some());
    assert!(choose(&mut codex, "readOnly").writes.is_empty());
    assert_eq!(codex.quiet_deadline(), shows);
    codex.expire_outcome(shows.unwrap()).unwrap();
    assert_eq!(codex.permission_mode.as_deref(), Some("readOnly"));
}

fn turn(codex: &mut Codex, id: &str, boundary: &str, status: &str) -> Step {
    codex
        .receive(json!({"method":boundary,"params":{
            "threadId":"thread-exact","turn":{"id":id,"status":status,"items":[]}}}))
        .unwrap()
}

/// Codex names the profile as `step` asks, and then takes `mode`.
fn by_way_of_the_profile(codex: &mut Codex, step: &Step, mode: &str) {
    let (approval, sandbox) = permission_settings(mode).unwrap();
    let named = step
        .writes
        .iter()
        .find(|frame| frame["params"]["permissions"] == PROFILE)
        .expect("the profile is named");
    answer(codex, named);
    let taken = report(codex, "on-request", "workspaceWrite", Some(PROFILE));
    assert!(told_modes(&taken).is_empty());
    assert_eq!(taken.writes[0]["params"]["sandboxPolicy"]["type"], sandbox);
    answer(codex, &taken.writes[0]);
    report(codex, approval, sandbox, None);
    if let Some(at) = codex.quiet_deadline() {
        codex.expire_outcome(at).expect("the mode is in force");
    }
    assert_eq!(codex.permission_mode.as_deref(), Some(mode));
    assert!(!codex.mode_pending());
}

#[test]
fn a_mode_chosen_during_a_turn_goes_ahead_of_the_profile() {
    let mut codex = with_profile();
    turn(&mut codex, "running", "turn/started", "inProgress");
    let chosen = choose(&mut codex, "readOnly");
    assert_eq!(
        chosen.writes[0]["params"],
        json!({"threadId":"thread-exact","approvalPolicy":"on-request",
            "sandboxPolicy":{"type":"readOnly"}})
    );
    assert!(
        chosen
            .events
            .contains(&Event::NextPermissionMode(Some("readOnly".into())))
    );
    assert!(answer(&mut codex, &chosen.writes[0]).writes.is_empty());
    assert!(codex.outcome_deadline().is_none(), "its end can be far off");
    let reported = report(&mut codex, "on-request", "readOnly", None);
    assert!(reported.writes.is_empty());
    assert_eq!(errors(&reported), 0);
    assert!(choose(&mut codex, "readOnly").writes.is_empty());
    assert!(codex.outcome_deadline().is_none());

    let ended = turn(&mut codex, "running", "turn/completed", "completed");
    assert_eq!(told_modes(&ended), [Some("readOnly")]);
    assert_eq!(sent(&ended), ["thread/settings/update"]);
    by_way_of_the_profile(&mut codex, &ended, "readOnly");

    // Codex refuses it, and doesn't get it again.
    let mut codex = with_profile();
    turn(&mut codex, "running", "turn/started", "inProgress");
    let chosen = choose(&mut codex, "readOnly");
    let refused = refuse(&mut codex, &chosen.writes[0], -32600, "no");
    assert!(last_error(&refused).ends_with("no"));
    assert!(!codex.mode_pending());
    let ended = turn(&mut codex, "running", "turn/completed", "completed");
    assert!(ended.writes.is_empty());
    assert_eq!(codex.permission_mode.as_deref(), Some("yolo"));
}

/// Nothing tells yet whether the account has a profile, and a turn begins
/// before Codex says.
#[test]
fn a_mode_chosen_during_a_turn_does_not_wait_for_the_config() {
    let mut codex = full_access(json!({}));
    turn(&mut codex, "running", "turn/started", "inProgress");
    let chosen = choose(&mut codex, "readOnly");
    assert_eq!(sent(&chosen), ["thread/settings/update", "config/read"]);
    answer(&mut codex, &chosen.writes[0]);
    report(&mut codex, "on-request", "readOnly", None);
    // It has none, so the mode isn't sent again.
    let read = codex
        .receive(json!({"id":chosen.writes[1]["id"],"result":{"config":{}}}))
        .unwrap();
    assert!(read.writes.is_empty());
    let ended = turn(&mut codex, "running", "turn/completed", "completed");
    assert!(ended.writes.is_empty());
    assert_eq!(errors(&ended), 0);
    assert_eq!(codex.permission_mode.as_deref(), Some("readOnly"));
    assert!(!codex.mode_pending());
}

/// Answers the reads of Codex's queue that `step` asks for, which holds `ids`.
fn queue_holds(codex: &mut Codex, step: Step, ids: &[&str]) -> Vec<Value> {
    let data = ids
        .iter()
        .map(|id| json!({"id":id,"input":[{"type":"text","text":"Next"}]}))
        .collect::<Vec<_>>();
    let (mut lists, mut others): (Vec<_>, Vec<_>) = step
        .writes
        .into_iter()
        .partition(|frame| frame["method"] == "thread/queue/list");
    while let Some(list) = lists.pop() {
        let step = codex
            .receive(json!({"id":list["id"],"result":{"data":data.clone(),"nextCursor":null}}))
            .unwrap();
        for frame in step.writes {
            if frame["method"] == "thread/queue/list" {
                lists.push(frame);
            } else {
                others.push(frame);
            }
        }
    }
    others
}

fn queue_changed(codex: &mut Codex) -> Step {
    codex
        .receive(json!({"method":"thread/queue/changed","params":{"threadId":"thread-exact"}}))
        .unwrap()
}

fn queue(codex: &mut Codex) -> Step {
    codex
        .command(Command::Prompt {
            text: "Next".into(),
            attachments: Vec::new(),
            mode: PromptMode::Queue,
        })
        .unwrap()
}

#[test]
fn a_message_queued_before_the_choice_begins_in_the_mode() {
    let mut codex = with_profile();
    turn(&mut codex, "running", "turn/started", "inProgress");
    let queued = queue(&mut codex);
    assert_eq!(sent(&queued), ["thread/queue/add"]);
    let added = answer(&mut codex, &queued.writes[0]);
    assert!(queue_holds(&mut codex, added, &["first"]).is_empty());

    let chosen = choose(&mut codex, "readOnly");
    assert_eq!(
        chosen.writes[0]["params"]["sandboxPolicy"]["type"],
        "readOnly"
    );
    // Another goes to the queue behind the mode, and doesn't wait for more.
    assert!(queue(&mut codex).writes.is_empty());
    let taken = answer(&mut codex, &chosen.writes[0]);
    assert_eq!(sent(&taken), ["thread/queue/add"]);
    let added = answer(&mut codex, &taken.writes[0]);
    assert!(queue_holds(&mut codex, added, &["first", "second"]).is_empty());
    report(&mut codex, "on-request", "readOnly", None);
    let third = queue(&mut codex);
    assert_eq!(sent(&third), ["thread/queue/add"]);
    let added = answer(&mut codex, &third.writes[0]);
    assert!(queue_holds(&mut codex, added, &["first", "second"]).is_empty());

    // The profile isn't named while the queue can go on.
    for (id, left) in [
        ("running", &["first", "second"][..]),
        ("first", &["second"]),
        ("second", &[]),
    ] {
        if id != "running" {
            let mut began = turn(&mut codex, id, "turn/started", "inProgress");
            began.writes.extend(queue_changed(&mut codex).writes);
            let left = queue_holds(&mut codex, began, left);
            assert!(left.is_empty(), "{id}");
        }
        assert!(codex.outcome_deadline().is_none(), "{id}");
        let ended = turn(&mut codex, id, "turn/completed", "completed");
        let named = ended
            .writes
            .iter()
            .any(|frame| frame["params"]["permissions"] == PROFILE);
        assert_eq!(named, id == "second", "{id}");
        if named {
            by_way_of_the_profile(&mut codex, &ended, "readOnly");
        }
    }
}

/// As after a stop, which leaves the queue where it is.
#[test]
fn a_queue_that_does_not_go_on_holds_the_profile_up_for_a_moment_only() {
    let mut codex = with_profile();
    let changed = queue_changed(&mut codex);
    assert!(queue_holds(&mut codex, changed, &["first"]).is_empty());
    let chosen = choose(&mut codex, "readOnly");
    assert_eq!(
        chosen.writes[0]["params"]["sandboxPolicy"]["type"],
        "readOnly"
    );
    answer(&mut codex, &chosen.writes[0]);
    report(&mut codex, "on-request", "readOnly", None);
    let mut named = Step::default();
    for _ in 0..2 {
        if named.writes.is_empty() {
            let at = codex.outcome_deadline().expect("it waits only so long");
            named = codex.expire_outcome(at).unwrap();
        }
    }
    assert_eq!(named.writes[0]["params"]["permissions"], PROFILE);
}

#[test]
fn full_access_that_codex_refuses_leaves_the_profile_in_place() {
    let mut codex = adapter();
    codex
        .confirmed_policy
        .config_read(&json!({"config":{"default_permissions":PROFILE}}), false);
    report(&mut codex, "on-request", "workspaceWrite", Some(PROFILE));
    codex.confirmed_policy.attached(&json!({
        "approvalPolicy":"on-request","sandbox":{"type":"workspaceWrite"},
        "activePermissionProfile":{"id":PROFILE,"extends":":workspace"}}));
    let asked = choose(&mut codex, "yolo");
    // Until Codex answers it may have it.
    assert!(!codex.switches_at_once("readOnly"));
    refuse(&mut codex, &asked.writes[0], -32600, "no");
    let narrower = choose(&mut codex, "readOnly");
    assert_eq!(
        narrower.writes[0]["params"]["sandboxPolicy"]["type"],
        "readOnly"
    );
    assert_eq!(errors(&answer(&mut codex, &narrower.writes[0])), 0);

    // Once it took it, the profile is gone.
    let mut codex = with_profile();
    let asked = choose(&mut codex, "yolo");
    assert!(asked.writes.is_empty(), "it has that");
    let named = choose(&mut codex, "readOnly");
    assert_eq!(named.writes[0]["params"]["permissions"], PROFILE);
}

const FORK: &str = "f0e49307-af96-4edd-b23f-60b185fe4fea";

/// Forks the chat of `codex`, for which Codex names `sandbox`.
fn fork(codex: &mut Codex, sandbox: Value) -> Step {
    let fork = codex.command(Command::Branch { id: None }).unwrap();
    assert_eq!(sent(&fork), ["thread/fork"]);
    fork_made(codex, &fork, sandbox)
}

fn fork_made(codex: &mut Codex, fork: &Step, sandbox: Value) -> Step {
    codex
        .receive(json!({"id":fork.writes[0]["id"],"result":{
            "thread":{"id":FORK},"approvalPolicy":"on-request",
            "sandbox":sandbox}}))
        .unwrap()
}

fn told_fork(step: &Step) -> Option<&chat::ForkMade> {
    step.events.iter().rev().find_map(|event| match event {
        Event::ForkMade(fork) => Some(fork),
        _ => None,
    })
}

/// What `step` tells the fork's own process to do, and whether the fork opens
/// in it.
fn left_for_fork(step: &Step) -> (Value, bool) {
    let fork = told_fork(step).expect("it is told before it opens");
    assert_eq!(fork.id, FORK);
    let opened = Event::Forked(FORK.into());
    let opens = step.events.last() == Some(&opened);
    assert_eq!(step.events.contains(&opened), opens, "that comes last");
    let left = serde_json::from_str(&fork.left_to_do).unwrap_or_default();
    (left, opens)
}

/// Codex is asked for `method` alone, about the fork, which isn't open yet.
fn frees(step: &Step, method: &str) {
    assert_eq!(sent(step), [method]);
    assert_eq!(step.writes[0]["params"], json!({"threadId":FORK}));
    assert_eq!(errors(step), 0);
    assert!(!step.events.contains(&Event::Forked(FORK.into())));
}

/// Codex has answered for the mode and the goal of the fork in `step`, and
/// frees it, after which it opens. Gives what is told of it then.
fn opens(codex: &mut Codex, step: &Step) -> chat::ForkMade {
    frees(step, "thread/unsubscribe");
    assert_eq!(left_for_fork(step).0["unarchive"], true);
    let archives = answer(codex, &step.writes[0]);
    frees(&archives, "thread/archive");
    let unarchives = answer(codex, &archives.writes[0]);
    frees(&unarchives, "thread/unarchive");
    let opened = answer(codex, &unarchives.writes[0]);
    assert!(opened.writes.is_empty());
    assert_eq!(errors(&opened), 0);
    let (left, opens) = left_for_fork(&opened);
    assert!(opens && left["unarchive"].is_null());
    assert!(codex.forks.is_empty());
    told_fork(&opened).unwrap().clone()
}

/// A chat Codex has set to read only.
fn read_only() -> Codex {
    let mut codex = full_access(json!({"config":{}}));
    let asked = choose(&mut codex, "readOnly");
    answer(&mut codex, &asked.writes[0]);
    report(&mut codex, "on-request", "readOnly", None);
    codex
}

#[test]
fn a_fork_has_the_mode_of_its_chat_before_it_opens() {
    let forked = |sandbox: Value| {
        let mut codex = read_only();
        let made = fork(&mut codex, sandbox);
        (codex, made)
    };
    let has = |confirmed| chat::ForkMade {
        id: FORK.into(),
        permission_mode: Some("readOnly".into()),
        confirmed,
        left_to_do: String::new(),
    };
    let (mut codex, made) = forked(json!({"type":"readOnly"}));
    assert_eq!(opens(&mut codex, &made), has(true));

    let (mut codex, made) = forked(json!({"type":"workspaceWrite"}));
    assert_eq!(told_fork(&made), Some(&has(false)));
    assert!(!made.events.contains(&Event::Forked(FORK.into())));
    assert_eq!(
        made.writes[0]["params"],
        json!({"threadId":FORK,"approvalPolicy":"on-request",
            "sandboxPolicy":{"type":"readOnly"}})
    );
    let taken = answer(&mut codex, &made.writes[0]);
    assert_eq!(opens(&mut codex, &taken), has(true));
    assert!(!codex.mode_pending());

    // The mode has the same name, and the account's configuration gives more.
    let (mut codex, made) = forked(json!({"type":"readOnly","networkAccess":true}));
    assert_eq!(
        made.writes[0]["params"]["sandboxPolicy"],
        json!({"type":"readOnly"})
    );
    let taken = answer(&mut codex, &made.writes[0]);
    opens(&mut codex, &taken);

    // It opens without the mode as well, and tells that. What Codex says
    // later is no error of this chat.
    let (mut codex, made) = forked(json!({"type":"workspaceWrite"}));
    let refused = refuse(&mut codex, &made.writes[0], -32600, "no");
    assert_eq!(opens(&mut codex, &refused), has(false));
    let lates: [fn(&mut Codex, &Value) -> Step; 2] = [answer, |codex, request| {
        refuse(codex, request, -32600, "no")
    }];
    for late in lates {
        let (mut codex, made) = forked(json!({"type":"workspaceWrite"}));
        let given_up = overdue(&mut codex);
        let late = late(&mut codex, &made.writes[0]);
        assert!(late.events.is_empty() && late.writes.is_empty());
        assert_eq!(opens(&mut codex, &given_up), has(false));
    }
}

/// What Codex copies of an earlier turn can name the mode the chat had then.
#[test]
fn a_fork_of_an_earlier_turn_has_the_mode_of_its_chat_now() {
    let mut codex = read_only();
    let asked = choose(&mut codex, "yolo");
    answer(&mut codex, &asked.writes[0]);
    report(&mut codex, "never", "dangerFullAccess", None);
    codex.branch_points.push(chat::BranchPoint {
        id: "in-full-access".into(),
        label: "Go on".into(),
    });
    let asked = choose(&mut codex, "readOnly");
    answer(&mut codex, &asked.writes[0]);
    report(&mut codex, "on-request", "readOnly", None);

    let forking = codex
        .command(Command::Branch {
            id: Some("in-full-access".into()),
        })
        .unwrap();
    assert_eq!(sent(&forking), ["thread/fork"]);
    assert_eq!(forking.writes[0]["params"]["lastTurnId"], "in-full-access");
    let made = in_full_access(&mut codex, &forking);
    let has = |confirmed| chat::ForkMade {
        id: FORK.into(),
        permission_mode: Some("readOnly".into()),
        confirmed,
        left_to_do: String::new(),
    };
    assert_eq!(
        told_fork(&made),
        Some(&has(false)),
        "it is owed that at once"
    );
    assert!(!made.events.contains(&Event::Forked(FORK.into())));
    assert_eq!(sent(&made), ["thread/settings/update"]);
    assert_eq!(
        made.writes[0]["params"],
        json!({"threadId":FORK,"approvalPolicy":"on-request",
            "sandboxPolicy":{"type":"readOnly"}})
    );
    let taken = answer(&mut codex, &made.writes[0]);
    assert_eq!(opens(&mut codex, &taken), has(true));
}

/// Codex can still refuse it, and the chat is in read only until then.
#[test]
fn a_fork_does_not_get_a_wider_mode_that_is_on_its_way() {
    let mut codex = read_only();
    let forking = codex.command(Command::Branch { id: None }).unwrap();
    let chosen = choose(&mut codex, "yolo");
    assert_eq!(sent(&chosen), ["thread/settings/update"]);
    let made = in_full_access(&mut codex, &forking);
    assert_eq!(
        made.writes[0]["params"]["sandboxPolicy"],
        json!({"type":"readOnly"})
    );
    let taken = answer(&mut codex, &made.writes[0]);
    let fork = opens(&mut codex, &taken);
    assert_eq!(fork.permission_mode.as_deref(), Some("readOnly"));
}

/// Codex answers that the fork it made is in full access.
fn in_full_access(codex: &mut Codex, forking: &Step) -> Step {
    codex
        .receive(json!({"id":forking.writes[0]["id"],"result":{
            "thread":{"id":FORK},"approvalPolicy":"never",
            "sandbox":{"type":"dangerFullAccess"}}}))
        .unwrap()
}

/// The chat is in full access until Codex reports the choice, and a fork that
/// Codex made in that still gets the mode chosen.
#[test]
fn a_fork_has_the_mode_that_was_chosen_last() {
    let gets_read_only = |codex: &mut Codex, made: &Step| {
        assert_eq!(sent(made), ["thread/settings/update"]);
        assert_eq!(made.writes[0]["params"]["threadId"], FORK);
        assert_eq!(
            made.writes[0]["params"]["sandboxPolicy"],
            json!({"type":"readOnly"})
        );
        let taken = answer(codex, &made.writes[0]);
        let fork = opens(codex, &taken);
        assert_eq!(fork.permission_mode.as_deref(), Some("readOnly"));
        assert!(fork.confirmed);
    };
    for answered in [false, true] {
        let mut codex = full_access(json!({"config":{}}));
        let forking = codex.command(Command::Branch { id: None }).unwrap();
        let chosen = choose(&mut codex, "readOnly");
        assert_eq!(sent(&chosen), ["thread/settings/update"]);
        if answered {
            answer(&mut codex, &chosen.writes[0]);
        }
        let made = codex
            .receive(json!({"id":forking.writes[0]["id"],"result":{
                "thread":{"id":FORK},"approvalPolicy":"never",
                "sandbox":{"type":"dangerFullAccess"}}}))
            .unwrap();
        gets_read_only(&mut codex, &made);
    }
    // The profile is named for the chat first.
    let mut codex = with_profile();
    let forking = codex.command(Command::Branch { id: None }).unwrap();
    let named = choose(&mut codex, "readOnly");
    assert_eq!(named.writes[0]["params"]["permissions"], PROFILE);
    let made = fork_made(&mut codex, &forking, json!({"type":"workspaceWrite"}));
    gets_read_only(&mut codex, &made);
}

/// Its own process puts the profile back, as the chat's own would.
#[test]
fn a_fork_is_told_of_the_profile_it_has_yet_to_get() {
    let owed = json!({"profile":{"id":PROFILE},"goal":null});
    let left = |fork: &chat::ForkMade| serde_json::from_str::<Value>(&fork.left_to_do).ok();

    // The profile couldn't be named for the chat.
    let mut codex = with_profile();
    choose(&mut codex, "readOnly");
    let alone = overdue(&mut codex);
    set_alone(&mut codex, &alone, "readOnly");
    let made = fork(&mut codex, json!({"type":"readOnly"}));
    assert_eq!(left(&opens(&mut codex, &made)), Some(owed.clone()));

    // It is still on its way to the chat.
    let mut codex = with_profile();
    let forking = codex.command(Command::Branch { id: None }).unwrap();
    choose(&mut codex, "readOnly");
    let made = fork_made(&mut codex, &forking, json!({"type":"workspaceWrite"}));
    let taken = answer(&mut codex, &made.writes[0]);
    assert_eq!(left(&opens(&mut codex, &taken)), Some(owed));

    // Codex opened the fork in the profile.
    let mut codex = with_profile();
    let forking = codex.command(Command::Branch { id: None }).unwrap();
    choose(&mut codex, "readOnly");
    let made = codex
        .receive(json!({"id":forking.writes[0]["id"],"result":{
            "thread":{"id":FORK},"approvalPolicy":"on-request",
            "sandbox":{"type":"workspaceWrite"},
            "activePermissionProfile":{"id":PROFILE,"extends":":workspace"}}}))
        .unwrap();
    let taken = answer(&mut codex, &made.writes[0]);
    assert_eq!(opens(&mut codex, &taken).left_to_do, "");

    // Nor has full access anything to put back.
    let mut codex = with_profile();
    let forking = codex.command(Command::Branch { id: None }).unwrap();
    let made = codex
        .receive(json!({"id":forking.writes[0]["id"],"result":{
            "thread":{"id":FORK},"approvalPolicy":"never",
            "sandbox":{"type":"dangerFullAccess"}}}))
        .unwrap();
    assert_eq!(opens(&mut codex, &made).left_to_do, "");
}

#[test]
fn the_goal_of_a_fork_rests_until_the_fork_has_its_mode() {
    let rests = json!({"profile":null,"goal":{"createdAt":9,"objective":"Fix the build"}});
    let copied = json!({"goal":{"threadId":FORK,"objective":"Fix the build",
        "status":"paused","createdAt":9}});
    let forked = |sandbox: &str| {
        let mut codex = read_only();
        goal(&mut codex, "active");
        let made = fork(&mut codex, json!({"type":sandbox}));
        assert_eq!(made.writes[0]["method"], "thread/goal/set");
        assert_eq!(
            made.writes[0]["params"],
            json!({"threadId":FORK,"status":"paused","origin":"automatic"})
        );
        assert!(!made.events.contains(&Event::Forked(FORK.into())));
        (codex, made)
    };
    let left = |fork: &chat::ForkMade| serde_json::from_str::<Value>(&fork.left_to_do).ok();
    let paused = |codex: &mut Codex, made: &Step| {
        codex
            .receive(json!({"id":made.writes[0]["id"],"result":copied}))
            .unwrap()
    };

    // Whichever answer comes first, it opens after both.
    for goal_first in [true, false] {
        let (mut codex, made) = forked("workspaceWrite");
        assert_eq!(sent(&made), ["thread/goal/set", "thread/settings/update"]);
        let answered = if goal_first {
            assert!(paused(&mut codex, &made).writes.is_empty());
            answer(&mut codex, &made.writes[1])
        } else {
            assert!(answer(&mut codex, &made.writes[1]).writes.is_empty());
            paused(&mut codex, &made)
        };
        let fork = opens(&mut codex, &answered);
        assert_eq!(left(&fork), Some(rests.clone()));
        assert!(fork.confirmed);
        // The chat's own goes on.
        assert!(codex.goal_goes_on(false));
    }
    let (mut codex, made) = forked("readOnly");
    assert_eq!(sent(&made), ["thread/goal/set"]);
    let answered = paused(&mut codex, &made);
    assert_eq!(left(&opens(&mut codex, &answered)), Some(rests));

    // Codex copied none.
    let (mut codex, made) = forked("readOnly");
    let none = refuse(&mut codex, &made.writes[0], -32600, "no goal exists");
    assert_eq!(opens(&mut codex, &none).left_to_do, "");

    // Nor is one set going there that the person has just stopped here.
    let mut codex = read_only();
    goal(&mut codex, "active");
    let forking = codex.command(Command::Branch { id: None }).unwrap();
    let stop = codex
        .command(Command::Slash {
            command: "/goal pause".into(),
        })
        .unwrap();
    assert_eq!(sent(&stop), ["thread/goal/set"]);
    let made = fork_made(&mut codex, &forking, json!({"type":"readOnly"}));
    assert_eq!(sent(&made), ["thread/goal/set"]);
    let answered = paused(&mut codex, &made);
    assert_eq!(opens(&mut codex, &answered).left_to_do, "");
}

/// The fork is asked for `asks` last in a chat that has it in its own mode, and
/// Codex took what comes before.
fn freed_up_to(asks: &str) -> (Codex, Step) {
    let mut codex = read_only();
    let mut step = fork(&mut codex, json!({"type":"readOnly"}));
    while sent(&step) != [asks] {
        step = answer(&mut codex, &step.writes[0]);
    }
    (codex, step)
}

/// A chat for an edited message has what a fork gets, but for its goal: that
/// would go on there before the message is sent.
#[test]
fn an_edited_copy_gets_the_mode_of_the_chat_and_its_goal_rests() {
    let mut codex = read_only();
    goal(&mut codex, "active");
    let reply = |codex: &mut Codex, asked: &Step, turns: Value| {
        let id = &asked.writes[0]["id"];
        let listed = json!({"id":id,"result":{"data":turns,"nextCursor":null}});
        codex.receive(listed).unwrap()
    };
    let find = codex
        .branch_before("two/message/input/0", "Edited")
        .unwrap();
    let forking = reply(&mut codex, &find, json!([{"id":"two"},{"id":"one"}]));
    assert_eq!(sent(&forking), ["thread/fork"]);
    assert_eq!(forking.writes[0]["params"]["deferGoalContinuation"], true);
    let made = fork_made(&mut codex, &forking, json!({"type":"dangerFullAccess"}));
    let naming = reply(&mut codex, &made, json!([{"id":"one"}]));
    assert_eq!(sent(&naming), ["thread/name/set"]);
    let named = answer(&mut codex, &naming.writes[0]);
    assert_eq!(sent(&named), ["thread/goal/set", "thread/settings/update"]);
    assert_eq!(
        named.writes[1]["params"]["sandboxPolicy"],
        json!({"type":"readOnly"})
    );
    codex
        .receive(json!({"id":named.writes[0]["id"],"result":{"goal":{
            "threadId":FORK,"objective":"Fix the build","status":"paused","createdAt":7}}}))
        .unwrap();
    let mut step = answer(&mut codex, &named.writes[1]);
    while !step.writes.is_empty() {
        assert!(step.branched.is_none());
        step = answer(&mut codex, &step.writes[0]);
    }
    assert_eq!(step.branched, Some(Ok(FORK.into())));
    let copy = told_fork(&step).unwrap();
    assert_eq!(copy.permission_mode.as_deref(), Some("readOnly"));
    assert!(copy.confirmed);
    assert_eq!(copy.left_to_do, "");
}

/// Codex tells this chat of what it did to the fork, which isn't this chat.
#[test]
fn a_chat_goes_on_while_its_fork_is_freed() {
    let mut codex = read_only();
    let made = fork(&mut codex, json!({"type":"readOnly"}));
    for method in ["thread/archived", "thread/closed", "thread/unarchived"] {
        let told = codex
            .receive(json!({"method":method,"params":{"threadId":FORK}}))
            .unwrap();
        assert!(told.writes.is_empty() && told.events.is_empty(), "{method}");
    }
    assert_eq!(sent(&prompt(&mut codex).unwrap()), ["turn/start"]);
    opens(&mut codex, &made);
}

/// The fork opens in any case. Its own process is told to bring it back
/// wherever Codex can have archived it.
#[test]
fn a_fork_that_codex_does_not_free_opens_with_the_reason() {
    for (asks, archived) in [
        ("thread/unsubscribe", false),
        ("thread/archive", false),
        ("thread/unarchive", true),
    ] {
        let (mut codex, asked) = freed_up_to(asks);
        let refused = refuse(&mut codex, &asked.writes[0], -32600, "it is busy.");
        assert!(refused.writes.is_empty(), "{asks}");
        let (left, opens) = left_for_fork(&refused);
        assert!(opens, "{asks}");
        assert_eq!(left["unarchive"] == true, archived, "{asks}");
        assert!(last_error(&refused).contains(": it is busy. If"), "{asks}");
        assert!(codex.forks.is_empty(), "{asks}");
    }

    let lates: [fn(&mut Codex, &Value) -> Step; 2] = [answer, |codex, request| {
        refuse(codex, request, -32600, "no")
    }];
    for late in lates {
        for (asks, archived, after) in [
            ("thread/unsubscribe", false, None),
            // It can still be archived, and is brought back after that.
            ("thread/archive", true, Some("thread/unarchive")),
            ("thread/unarchive", true, None),
        ] {
            let (mut codex, asked) = freed_up_to(asks);
            let given_up = overdue(&mut codex);
            assert_eq!(sent(&given_up), Vec::from_iter(after), "{asks}");
            let (left, opens) = left_for_fork(&given_up);
            assert!(opens, "{asks}");
            assert_eq!(left["unarchive"] == true, archived, "{asks}");
            assert!(last_error(&given_up).contains("in time"), "{asks}");
            // What Codex answers after that opens nothing again.
            for request in asked.writes.iter().chain(&given_up.writes) {
                let late = late(&mut codex, request);
                assert!(late.events.is_empty() && late.writes.is_empty(), "{asks}");
            }
        }
    }
}

/// The rows that tell that the profile is still to follow.
fn profile_follows(step: &Step) -> usize {
    step.events
        .iter()
        .filter(|event| {
            matches!(event, Event::Item(Item { content: ItemContent::Text { text, .. }, .. })
            if text == "Read only is set. This account's own permission profile “mine” applies again once Codex has finished its queue.")
        })
        .count()
}

#[test]
fn a_queued_turn_without_the_profile_is_told_of_once() {
    let mut codex = with_profile();
    turn(&mut codex, "running", "turn/started", "inProgress");
    let changed = queue_changed(&mut codex);
    assert!(queue_holds(&mut codex, changed, &["first", "second"]).is_empty());
    let chosen = choose(&mut codex, "readOnly");
    answer(&mut codex, &chosen.writes[0]);
    let reported = report(&mut codex, "on-request", "readOnly", None);
    // The turn under way began before the choice.
    assert_eq!(profile_follows(&reported), 0);
    let mut told = Vec::new();
    for (ended, begun, left) in [
        ("running", "first", &["second"][..]),
        ("first", "second", &[]),
    ] {
        let ended = turn(&mut codex, ended, "turn/completed", "completed");
        let mut began = turn(&mut codex, begun, "turn/started", "inProgress");
        told.push(profile_follows(&ended) + profile_follows(&began));
        began.writes.extend(queue_changed(&mut codex).writes);
        assert!(queue_holds(&mut codex, began, left).is_empty());
    }
    assert_eq!(told, [1, 0]);
    let ended = turn(&mut codex, "second", "turn/completed", "completed");
    by_way_of_the_profile(&mut codex, &ended, "readOnly");

    // A turn that has it, or an account that has none, needs no word.
    let began = turn(&mut codex, "third", "turn/started", "inProgress");
    assert_eq!(profile_follows(&began), 0);
}

/// Codex has the first choice, so the profile still follows that.
#[test]
fn a_second_choice_that_is_refused_leaves_the_first_with_the_profile() {
    let mut codex = with_profile();
    turn(&mut codex, "running", "turn/started", "inProgress");
    let first = choose(&mut codex, "readOnly");
    answer(&mut codex, &first.writes[0]);
    report(&mut codex, "on-request", "readOnly", None);
    let second = choose(&mut codex, "workspaceWrite");
    assert_eq!(sent(&second), ["thread/settings/update"]);
    assert!(queue(&mut codex).writes.is_empty());
    assert!(codex.keeps_another().is_err());
    let refused = refuse(&mut codex, &second.writes[0], -32600, "no");
    assert!(last_error(&refused).ends_with("no"));
    assert!(codex.keeps_another().is_ok());
    // The message was meant for a mode that allows more, so it goes on in this.
    let goes_on = queue_holds(&mut codex, refused, &[]);
    assert_eq!(goes_on.len(), 1);
    assert_eq!(goes_on[0]["method"], "thread/queue/add");
    let added = answer(&mut codex, &goes_on[0]);
    assert!(queue_holds(&mut codex, added, &["next"]).is_empty());
    assert_eq!(codex.next_mode_told.as_deref(), Some("readOnly"));
    let ended = turn(&mut codex, "running", "turn/completed", "completed");
    assert!(
        ended
            .writes
            .iter()
            .all(|frame| frame["params"]["permissions"] != PROFILE)
    );
    let mut began = turn(&mut codex, "next", "turn/started", "inProgress");
    began.writes.extend(queue_changed(&mut codex).writes);
    assert!(queue_holds(&mut codex, began, &[]).is_empty());
    let ended = turn(&mut codex, "next", "turn/completed", "completed");
    by_way_of_the_profile(&mut codex, &ended, "readOnly");
}

/// Full access that was chosen while the profile was on its way is asked for
/// only after that, and leaves it then.
#[test]
fn quick_choices_through_full_access_keep_the_profile() {
    let mut codex = with_profile();
    let named = choose(&mut codex, "readOnly");
    assert!(choose(&mut codex, "yolo").writes.is_empty());
    answer(&mut codex, &named.writes[0]);
    let full = report(&mut codex, "on-request", "workspaceWrite", Some(PROFILE));
    assert_eq!(
        full.writes[0]["params"]["sandboxPolicy"]["type"],
        "dangerFullAccess"
    );
    assert!(choose(&mut codex, "readOnly").writes.is_empty());
    let named = answer(&mut codex, &full.writes[0]);
    assert_eq!(named.writes[0]["params"]["permissions"], PROFILE);
    report(&mut codex, "never", "dangerFullAccess", None);
    by_way_of_the_profile(&mut codex, &named, "readOnly");
}

/// The goal goes on neither in the first mode nor in the profile's own.
#[test]
fn a_goal_rests_until_the_mode_that_follows_the_profile_is_in_force() {
    let mut codex = with_profile();
    goal(&mut codex, "active");
    turn(&mut codex, "running", "turn/started", "inProgress");
    let pause = choose(&mut codex, "readOnly");
    let mut steps = Vec::new();
    let ahead = goal_paused(&mut codex, &pause);
    assert_eq!(
        ahead.writes[0]["params"]["sandboxPolicy"]["type"],
        "readOnly"
    );
    steps.push(goal(&mut codex, "paused"));
    steps.push(answer(&mut codex, &ahead.writes[0]));
    steps.push(report(&mut codex, "on-request", "readOnly", None));
    let mut ended = turn(&mut codex, "running", "turn/completed", "completed");
    while !ended
        .writes
        .iter()
        .any(|frame| frame["params"]["permissions"] == PROFILE)
    {
        steps.push(ended);
        let at = codex.outcome_deadline().expect("it waits only so long");
        ended = codex.expire_outcome(at).unwrap();
    }
    let profile = ended.writes[0].clone();
    steps.push(ended);
    steps.push(answer(&mut codex, &profile));
    let named = report(&mut codex, "on-request", "workspaceWrite", Some(PROFILE));
    let mode = named.writes[0].clone();
    steps.push(named);
    steps.push(answer(&mut codex, &mode));
    assert!(
        steps
            .iter()
            .all(|step| !sent(step).contains(&"thread/goal/set"))
    );
    let mut there = report(&mut codex, "on-request", "readOnly", None);
    while !sent(&there).contains(&"thread/goal/set") {
        let at = codex.outcome_deadline().expect("it waits only so long");
        there = codex.expire_outcome(at).unwrap();
    }
    assert_eq!(codex.permission_mode.as_deref(), Some("readOnly"));
    assert_eq!(there.writes[0]["params"]["status"], "active");
}

/// The model reaches a goal that waits for the mode, and doesn't set it going.
#[test]
fn a_model_picked_while_a_goal_waits_for_the_mode_does_not_set_it_going() {
    for resumed_meanwhile in [false, true] {
        let mut codex = with_profile();
        codex.models.push(Model {
            id: "next-model".into(),
            label: "next-model".into(),
            reasoning: vec!["high".into()],
        });
        let pick = |codex: &mut Codex| {
            codex
                .command(Command::SetModel {
                    model: "next-model".into(),
                    reasoning: Some("high".into()),
                })
                .unwrap()
        };
        goal(
            &mut codex,
            if resumed_meanwhile {
                "paused"
            } else {
                "active"
            },
        );
        let chosen = choose(&mut codex, "readOnly");
        let (named, model) = if resumed_meanwhile {
            assert!(pick(&mut codex).writes.is_empty());
            let resumed = codex.command(Command::Slash {
                command: "/goal resume".into(),
            });
            (chosen, resumed.unwrap())
        } else {
            let named = goal_paused(&mut codex, &chosen);
            (named, pick(&mut codex))
        };
        assert_eq!(named.writes[0]["params"]["permissions"], PROFILE);
        assert_eq!(sent(&model), ["thread/settings/update"]);
        assert_eq!(
            model.writes[0]["params"],
            json!({"threadId":"thread-exact","model":"next-model","effort":"high"})
        );

        // Codex reports the mode it still has along with the model.
        let mut steps = vec![answer(&mut codex, &model.writes[0])];
        steps.push(
            codex
                .receive(
                    json!({"method":"thread/settings/updated","params":{"threadId":"thread-exact",
                    "threadSettings":{"model":"next-model","effort":"high","approvalPolicy":"never",
                        "sandboxPolicy":{"type":"dangerFullAccess"},"activePermissionProfile":null}}}),
                )
                .unwrap(),
        );
        steps.push(answer(&mut codex, &named.writes[0]));
        let taken = report(&mut codex, "on-request", "workspaceWrite", Some(PROFILE));
        assert_eq!(sent(&taken), ["thread/settings/update"]);
        assert_eq!(
            taken.writes[0]["params"]["sandboxPolicy"]["type"],
            "readOnly"
        );
        for step in &steps {
            assert!(sent(step).is_empty(), "{resumed_meanwhile}");
        }

        let mut there = answer(&mut codex, &taken.writes[0]);
        if !sent(&there).contains(&"thread/goal/set") {
            there = report(&mut codex, "on-request", "readOnly", None);
        }
        while !sent(&there).contains(&"thread/goal/set") {
            let at = codex.outcome_deadline().expect("it waits only so long");
            there = codex.expire_outcome(at).unwrap();
        }
        assert!(codex.mode_in_force());
        assert_eq!(there.writes[0]["params"]["status"], "active");
    }
}

/// `codex` was opened in `launch`, and only Codex's own record says that the
/// chat had `mode`.
fn recorded(mut codex: Codex, mode: &str, launch: &str) -> Codex {
    codex.await_permission_mode(mode);
    codex.awaited_mode_is_recorded();
    codex.opened_in(Some(launch));
    codex
}

#[test]
fn a_message_goes_out_where_codex_does_not_take_a_mode_nobody_chose() {
    for answered in [true, false] {
        let mut codex = recorded(full_access(json!({"config":{}})), "readOnly", "yolo");
        let asked = choose(&mut codex, "readOnly");
        assert_eq!(sent(&asked), ["thread/settings/update"]);
        assert!(prompt(&mut codex).unwrap().writes.is_empty());
        let goes = if answered {
            refuse(&mut codex, &asked.writes[0], -32600, "no")
        } else {
            overdue(&mut codex)
        };
        assert_eq!(sent(&goes), ["turn/start"], "{answered}");
        assert_eq!(codex.permission_mode.as_deref(), Some("yolo"));
        assert!(!codex.mode_pending(), "{answered}");
    }

    // One that somebody chose since isn't let go like that.
    let mut codex = recorded(full_access(json!({"config":{}})), "readOnly", "yolo");
    // Something in Codex's queue could begin in the mode before.
    codex.queue_stale = true;
    let chosen = choose(&mut codex, "workspaceWrite");
    assert!(prompt(&mut codex).unwrap().writes.is_empty());
    let refused = refuse(&mut codex, &chosen.writes[0], -32600, "no");
    assert!(!sent(&refused).contains(&"turn/start"));
    assert!(!codex.holds_a_message());
}

#[test]
fn a_thread_left_in_the_profiles_own_mode_goes_on_where_nobody_chose_another() {
    // Opened in full access, it has less now.
    let mut codex = recorded(with_profile(), "readOnly", "yolo");
    let mode = past_the_profile(&mut codex, "readOnly");
    assert!(prompt(&mut codex).unwrap().writes.is_empty());
    let goes = refuse(&mut codex, &mode, -32600, "no");
    assert_eq!(sent(&goes), ["turn/start"]);
    assert_eq!(codex.permission_mode.as_deref(), Some("workspaceWrite"));

    // Opened in less than the profile's own mode, it gets that one again first.
    let mut codex = recorded(with_profile(), "readOnly", "readOnly");
    let mode = past_the_profile(&mut codex, "readOnly");
    assert!(prompt(&mut codex).unwrap().writes.is_empty());
    let again = refuse(&mut codex, &mode, -32600, "no");
    assert_eq!(sent(&again), ["thread/settings/update"]);
    assert_eq!(
        again.writes[0]["params"]["sandboxPolicy"]["type"],
        "readOnly"
    );
    // The message comes back where Codex takes neither, and the next one asks
    // once more by itself.
    let refused = refuse(&mut codex, &again.writes[0], -32600, "no");
    assert!(sent(&refused).is_empty());
    let next = prompt(&mut codex).unwrap();
    assert_eq!(sent(&next), ["thread/settings/update"]);
    let goes = answer(&mut codex, &next.writes[0]);
    assert_eq!(sent(&goes), ["turn/start"]);
}

/// The project was turned off, so what the thread was opened in isn't asked for
/// whole again, nor does it stay in more than it was held to.
#[test]
fn a_thread_goes_on_within_a_project_that_is_off_where_nobody_chose_a_mode() {
    for (launch, sandbox) in [
        ("workspaceWrite", "workspaceWrite"),
        ("yolo", "dangerFullAccess"),
    ] {
        for answered in [true, false] {
            let mut codex = with_profile();
            codex.trust = Some(crate::project_trust::CodexTrust {
                limits: [("approvalPolicy", "untrusted")].into(),
                ..Default::default()
            });
            let mut codex = recorded(codex, "readOnly", launch);
            let mode = past_the_profile(&mut codex, "readOnly");
            assert!(prompt(&mut codex).unwrap().writes.is_empty());
            let again = if answered {
                refuse(&mut codex, &mode, -32600, "no")
            } else {
                overdue(&mut codex)
            };
            assert_eq!(sent(&again), ["thread/settings/update"], "{launch}");
            let asked = &again.writes[0]["params"];
            assert_eq!(asked["approvalPolicy"], "untrusted", "{launch}");
            assert_eq!(asked["sandboxPolicy"]["type"], sandbox);
            answer(&mut codex, &again.writes[0]);
            assert!(!codex.chose_permissions, "subagents are held as well");
        }
    }
}

/// Nor does a goal wait for a mode that Codex says nothing of.
#[test]
fn a_goal_goes_on_where_codex_does_not_take_a_mode_nobody_chose() {
    let mut codex = recorded(full_access(json!({"config":{}})), "readOnly", "yolo");
    goal(&mut codex, "active");
    let pause = choose(&mut codex, "readOnly");
    let asked = goal_paused(&mut codex, &pause);
    assert_eq!(sent(&asked), ["thread/settings/update"]);
    let goes = overdue(&mut codex);
    assert_eq!(sent(&goes), ["thread/goal/set"]);
    assert_eq!(goes.writes[0]["params"]["status"], "active");
}

/// Whoever offered it hears that it isn't taken, however Codex left it, and has
/// no reason to offer it again.
#[test]
fn a_mode_nobody_chose_is_told_as_not_taken_once_it_is_let_go() {
    let told = |step: &Step| {
        let told = step
            .events
            .iter()
            .rposition(|event| *event == Event::PermissionModeRefused("readOnly".into()));
        let shown = step
            .events
            .iter()
            .rposition(|event| matches!(event, Event::PermissionMode(_)));
        told.is_some() && told > shown
    };
    // Refused for good, for the moment only, or not answered.
    for error in [Some((-32600, "no")), Some((-32001, "busy")), None] {
        let mut codex = recorded(full_access(json!({"config":{}})), "readOnly", "yolo");
        goal(&mut codex, "active");
        let pause = choose(&mut codex, "readOnly");
        let asked = goal_paused(&mut codex, &pause);
        assert!(!told(&asked));
        let goes = match error {
            Some((code, why)) => refuse(&mut codex, &asked.writes[0], code, why),
            None => overdue(&mut codex),
        };
        assert!(told(&goes), "{error:?}");
        assert_eq!(goes.writes[0]["params"]["status"], "active", "{error:?}");
        // It rests until Codex has it going again.
        assert!(codex.goals.waits());
        answer(&mut codex, &goes.writes[0]);
        goal(&mut codex, "active");
        assert!(!codex.goals.waits());
        // A mode that shows afterwards doesn't take that back.
        assert!(told(&report(&mut codex, "never", "dangerFullAccess", None)));
        // Once someone chooses it, it is theirs.
        let mut chosen = codex;
        choose(&mut chosen, "readOnly");
        assert!(chosen.recorded.is_none());
        assert!(!told(&report(
            &mut chosen,
            "never",
            "dangerFullAccess",
            None
        )));
    }
}

/// From then on the same mode is the person's choice.
#[test]
fn a_mode_chosen_after_it_was_let_go_counts_as_the_persons() {
    for answered in [true, false] {
        let not_taken = |codex: &mut Codex, asked: &Step| {
            assert_eq!(sent(asked), ["thread/settings/update"]);
            if answered {
                refuse(codex, &asked.writes[0], -32600, "no")
            } else {
                overdue(codex)
            }
        };
        let mut codex = recorded(full_access(json!({"config":{}})), "readOnly", "yolo");
        goal(&mut codex, "active");
        let pause = choose(&mut codex, "readOnly");
        let asked = goal_paused(&mut codex, &pause);
        goal(&mut codex, "paused");
        let goes = not_taken(&mut codex, &asked);
        assert_eq!(goes.writes[0]["params"]["status"], "active");
        answer(&mut codex, &goes.writes[0]);
        goal(&mut codex, "active");

        let pause = choose(&mut codex, "readOnly");
        let asked = goal_paused(&mut codex, &pause);
        goal(&mut codex, "paused");
        assert!(prompt(&mut codex).unwrap().writes.is_empty());
        let stays = not_taken(&mut codex, &asked);
        assert!(sent(&stays).is_empty(), "{answered}");
        assert!(!codex.holds_a_message());
        assert!(!codex.goal_goes_on(false));
        assert!(!codex.goals.waits(), "it stays paused");
        assert!(rows(&stays).iter().any(|row| row.contains("/goal resume")));
    }

    // Left in the profile's own mode, it asks for no other by itself then.
    let mut codex = recorded(with_profile(), "readOnly", "readOnly");
    let mode = past_the_profile(&mut codex, "readOnly");
    refuse(&mut codex, &mode, -32600, "no");
    let again = choose(&mut codex, "readOnly");
    assert_eq!(sent(&again), ["thread/settings/update"]);
    assert!(prompt(&mut codex).unwrap().writes.is_empty());
    assert!(sent(&refuse(&mut codex, &again.writes[0], -32600, "no")).is_empty());
    assert!(!codex.holds_a_message());
    assert!(prompt(&mut codex).is_err(), "the chat has no mode");
}

/// Read only went ahead of the profile during a turn, and workspace write was
/// chosen before Codex had the profile.
#[test]
fn a_wider_mode_that_is_given_up_does_not_hide_that_the_profile_is_missing() {
    for answered in [true, false] {
        let mut codex = with_profile();
        turn(&mut codex, "running", "turn/started", "inProgress");
        let ahead = choose(&mut codex, "readOnly");
        answer(&mut codex, &ahead.writes[0]);
        report(&mut codex, "on-request", "readOnly", None);
        let ended = turn(&mut codex, "running", "turn/completed", "completed");
        assert_eq!(ended.writes[0]["params"]["permissions"], PROFILE);
        assert!(choose(&mut codex, "workspaceWrite").writes.is_empty());
        assert!(prompt(&mut codex).unwrap().writes.is_empty());
        let alone = overdue(&mut codex);
        assert_eq!(
            alone.writes[0]["params"]["sandboxPolicy"]["type"],
            "workspaceWrite"
        );
        let given_up = if answered {
            refuse(&mut codex, &alone.writes[0], -32600, "no")
        } else {
            overdue(&mut codex)
        };
        let told = rows(&given_up);
        assert!(
            told.iter()
                .any(|row| row.starts_with("Read only stays set, but") && row.contains(PROFILE)),
            "{told:?}"
        );
        // The message goes out in the mode that stays.
        let mut writes = given_up.writes;
        while codex.mode_pending() {
            let at = codex.outcome_deadline().expect("it waits only so long");
            writes.extend(codex.expire_outcome(at).unwrap().writes);
        }
        assert!(writes.iter().any(|frame| frame["method"] == "turn/start"));
        assert_eq!(codex.permission_mode.as_deref(), Some("readOnly"));
    }
}

/// Full access was chosen after the narrower mode went ahead of the profile.
#[test]
fn the_profile_still_follows_where_codex_does_not_take_full_access() {
    for answered in [true, false] {
        let mut codex = with_profile();
        turn(&mut codex, "running", "turn/started", "inProgress");
        let ahead = choose(&mut codex, "readOnly");
        answer(&mut codex, &ahead.writes[0]);
        report(&mut codex, "on-request", "readOnly", None);
        let full = choose(&mut codex, "yolo");
        assert_eq!(
            full.writes[0]["params"]["sandboxPolicy"]["type"],
            "dangerFullAccess"
        );
        if answered {
            refuse(&mut codex, &full.writes[0], -32600, "no");
        } else {
            overdue(&mut codex);
        }
        let mut step = turn(&mut codex, "running", "turn/completed", "completed");
        while !step
            .writes
            .iter()
            .any(|frame| frame["params"]["permissions"] == PROFILE)
        {
            assert!(sent(&step).is_empty(), "{answered}");
            let at = codex.outcome_deadline().expect("it waits only so long");
            step = codex.expire_outcome(at).unwrap();
        }
        by_way_of_the_profile(&mut codex, &step, "readOnly");
    }
}

/// The mode the goal rested for is there, whatever becomes of a wider one.
#[test]
fn a_goal_goes_on_in_the_mode_that_stays_where_codex_does_not_take_a_wider_one() {
    for answered in [true, false] {
        let mut codex = full_access(json!({"config":{}}));
        goal(&mut codex, "active");
        let pause = choose(&mut codex, "readOnly");
        let asked = goal_paused(&mut codex, &pause);
        answer(&mut codex, &asked.writes[0]);
        report(&mut codex, "on-request", "readOnly", None);
        let wider = choose(&mut codex, "workspaceWrite");
        assert_eq!(sent(&wider), ["thread/settings/update"]);
        assert!(prompt(&mut codex).unwrap().writes.is_empty());
        let mut writes = Vec::new();
        if answered {
            writes.extend(refuse(&mut codex, &wider.writes[0], -32600, "no").writes);
        }
        while codex.mode_pending() {
            assert!(writes.is_empty(), "nothing goes out before the mode");
            let at = codex.outcome_deadline().expect("it waits only so long");
            writes.extend(codex.expire_outcome(at).unwrap().writes);
        }
        let methods = writes
            .iter()
            .filter_map(|frame| frame["method"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(methods, ["turn/start", "thread/goal/set"], "{answered}");
        assert_eq!(writes[1]["params"]["status"], "active");
        assert_eq!(codex.permission_mode.as_deref(), Some("readOnly"));
    }

    // A narrower one that Codex says nothing of leaves the goal paused.
    let mut codex = full_access(json!({"config":{}}));
    goal(&mut codex, "active");
    let pause = choose(&mut codex, "readOnly");
    goal_paused(&mut codex, &pause);
    assert!(prompt(&mut codex).unwrap().writes.is_empty());
    assert!(sent(&overdue(&mut codex)).is_empty());
    assert!(!codex.goal_goes_on(false));
}

/// The profile still follows the first mode, and the goal goes on after that.
#[test]
fn a_goal_goes_on_behind_the_profile_where_codex_refuses_a_wider_mode() {
    let mut codex = with_profile();
    goal(&mut codex, "active");
    turn(&mut codex, "running", "turn/started", "inProgress");
    let pause = choose(&mut codex, "readOnly");
    let ahead = goal_paused(&mut codex, &pause);
    goal(&mut codex, "paused");
    answer(&mut codex, &ahead.writes[0]);
    report(&mut codex, "on-request", "readOnly", None);
    let wider = choose(&mut codex, "workspaceWrite");
    refuse(&mut codex, &wider.writes[0], -32600, "no");
    let mut ended = turn(&mut codex, "running", "turn/completed", "completed");
    while !ended
        .writes
        .iter()
        .any(|frame| frame["params"]["permissions"] == PROFILE)
    {
        assert!(sent(&ended).is_empty());
        let at = codex.outcome_deadline().expect("it waits only so long");
        ended = codex.expire_outcome(at).unwrap();
    }
    by_way_of_the_profile(&mut codex, &ended, "readOnly");
    assert!(codex.goal_goes_on(false));
}

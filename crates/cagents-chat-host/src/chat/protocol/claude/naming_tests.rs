//! Asking Claude Code for a title. The requests and answers are those of
//! Claude Code 2.1.354.
use super::*;

const SESSION: &str = "0e0a6a52-5a0c-4a43-9d6c-2c2a3e0d7c11";

fn connected(version: &str) -> Claude {
    let mut adapter = Claude {
        ready: true,
        session_id: Some(SESSION.into()),
        ..Default::default()
    };
    adapter
        .receive(json!({"type":"system","subtype":"init","claude_code_version":version}))
        .unwrap();
    adapter
}

fn prompt(adapter: &mut Claude, text: &str) {
    adapter
        .send_prompt(text.into(), vec![], PromptMode::Send)
        .unwrap();
    let id = format!("m-{}", adapter.attention_generation);
    adapter
        .receive(json!({"type":"stream_event",
            "event":{"type":"message_start","message":{"id":id}}}))
        .unwrap();
}

/// A turn that answers `text` with `answer`, as it ends.
fn turn(adapter: &mut Claude, text: &str, answer: &str) -> Step {
    prompt(adapter, text);
    adapter
        .receive(json!({"type":"result","subtype":"success","is_error":false,
            "uuid":uuid::Uuid::new_v4(),"result":answer}))
        .unwrap()
}

fn asked(step: &Step) -> Option<&Value> {
    let mut asked = step
        .writes
        .iter()
        .filter(|write| write["request"]["subtype"] == "generate_session_title");
    let first = asked.next();
    assert!(asked.next().is_none(), "asked twice at once");
    first
}

fn answer(adapter: &mut Claude, request: &Value, mut response: Value) -> Step {
    response["request_id"] = request["request_id"].clone();
    adapter
        .receive(json!({"type":"control_response","response":response}))
        .unwrap()
}

fn titled(title: Value) -> Value {
    json!({"subtype":"success","response":{"title":title}})
}

fn launch_in(directory: &Path, config: &Path) -> Launch {
    Launch {
        provider: Provider::Claude,
        session_id: None,
        recipe: crate::model::LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: directory.into(),
            environment: [
                ("HOME".into(), directory.to_str().unwrap().into()),
                ("CLAUDE_CONFIG_DIR".into(), config.to_str().unwrap().into()),
            ]
            .into(),
            unset_environment: Default::default(),
        },
        draft_model: None,
    }
}

fn title(step: &Step) -> Option<&str> {
    step.events.iter().find_map(|event| match event {
        Event::Session { id, title } if id == SESSION => title.as_deref(),
        _ => None,
    })
}

#[test]
fn a_chat_is_titled_once_after_its_first_turn() {
    let mut adapter = connected("2.1.354");
    let ended = turn(
        &mut adapter,
        "see the agent in this channel",
        "It is stuck on a lock in the tile cache.",
    );
    let request = asked(&ended).expect("a title is asked for").clone();
    assert_eq!(
        request["request"],
        json!({"subtype":"generate_session_title","persist":true,
            "description":"see the agent in this channel\n\nIt is stuck on a lock in the tile cache."})
    );
    // Nothing waits for it: not the chat, a close or what is written first.
    assert!(!adapter.activity.is_busy());
    assert!(!adapter.control_pending());
    assert!(adapter.expendable_write(&request));

    // It can come while the next turn runs, which goes on.
    prompt(&mut adapter, "fix that");
    let named = answer(&mut adapter, &request, titled("Fix tile cache lock".into()));
    assert_eq!(title(&named), Some("Fix tile cache lock"));
    assert_eq!(named.events.len(), 1, "{:?}", named.events);
    assert!(named.writes.is_empty());
    assert!(adapter.activity.is_busy());

    adapter
        .receive(json!({"type":"result","subtype":"success","is_error":false}))
        .unwrap();
    assert!(asked(&turn(&mut adapter, "now add a test for it", "Added.")).is_none());
}

#[test]
fn a_title_that_cannot_be_had_changes_nothing_and_is_not_asked_for_again() {
    for refusal in [
        titled(Value::Null),
        json!({"subtype":"error",
            "error":"Unsupported control request subtype: generate_session_title"}),
    ] {
        let mut adapter = connected("2.1.354");
        let ended = turn(&mut adapter, "fix the login bug", "Done.");
        let request = asked(&ended).unwrap().clone();
        let step = answer(&mut adapter, &request, refusal);
        assert!(step.events.is_empty(), "{:?}", step.events);
        assert!(step.writes.is_empty());
        assert!(asked(&turn(&mut adapter, "fix the logout bug", "Done.")).is_none());
    }
}

#[test]
fn no_title_is_asked_for_where_none_is_needed_or_known() {
    // Claude Code from before the request.
    let mut older = connected("2.1.71");
    assert!(asked(&turn(&mut older, "fix the login bug", "Done.")).is_none());

    // Somebody named it. The helper's own adapter is told as it is made.
    let mut named = connected("2.1.354");
    named.already_named();
    assert!(asked(&turn(&mut named, "fix the login bug", "Done.")).is_none());

    // A greeting or a command of its own says nothing of what it is about,
    // and the first message that does names it.
    let mut greeted = connected("2.1.354");
    assert!(asked(&turn(&mut greeted, "hello", "Hi! What can I do?")).is_none());
    assert!(asked(&turn(&mut greeted, "/model opus", "Set the model.")).is_none());
    assert!(asked(&turn(&mut greeted, "fix the login bug", "Done.")).is_some());
}

/// The first words of such an agent name no task, so its chat has the most to
/// gain from a title.
#[test]
fn an_agent_told_only_what_to_read_is_titled_by_what_it_answers() {
    for brief in [
        "Read first: /srv/briefs/gate.md",
        "You review pull requests for the editor.",
    ] {
        let mut adapter = connected("2.1.354");
        let ended = turn(&mut adapter, brief, "Pull request 12 is ready to land.");
        assert_eq!(
            asked(&ended).unwrap()["request"]["description"],
            format!("{brief}\n\nPull request 12 is ready to land.")
        );
    }
}

#[test]
fn a_chat_with_a_title_is_not_asked_for_another() {
    let directory = tempfile::tempdir().unwrap();
    let cwd = directory.path().canonicalize().unwrap();
    let launch = launch_in(&cwd, &cwd.join("config"));
    let key = cwd.to_str().unwrap();
    let key = key.replace(|c: char| !c.is_ascii_alphanumeric(), "-");
    let project = cwd.join("config/projects").join(key);
    std::fs::create_dir_all(&project).unwrap();
    let path = project.join(format!("{SESSION}.jsonl"));
    for (name, expected) in [(None, true), (Some("Login bug"), false)] {
        let mut lines = vec![json!({"type":"user","sessionId":SESSION,"cwd":cwd,
            "message":{"content":"fix the login bug"}})];
        lines
            .extend(name.map(|name| json!({"type":"ai-title","sessionId":SESSION,"aiTitle":name})));
        let lines: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(&path, lines).unwrap();
        let mut adapter = connected("2.1.354");
        adapter.titles = super::super::claude_titles::ClaudeTitles::new(&launch);
        let ended = turn(&mut adapter, "fix the login bug", "Done.");
        assert_eq!(title(&ended), name);
        assert_eq!(asked(&ended).is_some(), expected);
    }
}

#[test]
fn a_turn_that_did_not_end_well_asks_for_no_title() {
    let mut adapter = connected("2.1.354");
    prompt(&mut adapter, "fix the login bug");
    let failed = adapter
        .receive(
            json!({"type":"result","subtype":"error_during_execution","is_error":true,
            "errors":["API Error"]}),
        )
        .unwrap();
    assert!(asked(&failed).is_none());
    // The next that does asks, for what the first asked.
    let ended = turn(&mut adapter, "go on", "The token had expired.");
    assert_eq!(
        asked(&ended).unwrap()["request"]["description"],
        "fix the login bug\n\nThe token had expired."
    );
}

#[test]
fn a_cleared_conversation_is_titled_anew_and_takes_no_late_title() {
    let mut adapter = connected("2.1.354");
    let ended = turn(&mut adapter, "fix the login bug", "Done.");
    let request = asked(&ended).unwrap().clone();
    adapter.reset_conversation(&mut Step::default());
    adapter.session_id = Some(uuid::Uuid::new_v4().to_string());
    let late = answer(&mut adapter, &request, titled("Fix login bug".into()));
    assert!(late.events.is_empty(), "{:?}", late.events);
    assert!(asked(&turn(&mut adapter, "write the release notes", "Done.")).is_some());
}

#[test]
fn only_the_start_of_a_long_message_and_answer_is_sent() {
    let mut adapter = connected("2.1.354");
    let long = format!("fix the login bug {}", "é".repeat(50_000));
    let ended = turn(&mut adapter, &long, &long);
    let sent = asked(&ended).unwrap()["request"]["description"]
        .as_str()
        .unwrap();
    assert!(sent.len() <= 3_002, "{}", sent.len());
    assert!(sent.starts_with("fix the login bug é"));
}

#[test]
fn the_helper_is_told_that_a_chat_is_named() {
    let directory = tempfile::tempdir().unwrap();
    let launch = launch_in(directory.path(), directory.path());
    for named in [false, true] {
        let (_, mut adapter) = create(&launch).unwrap();
        if named {
            adapter.already_named();
        }
        let prepared = adapter
            .provider_metadata()
            .prepared_claude_identity()
            .unwrap();
        let wire = serde_json::to_string(&prepared).unwrap();
        let (_, helper) = create_prepared(&launch, serde_json::from_str(&wire).unwrap()).unwrap();
        let told = helper
            .provider_metadata()
            .prepared_claude_identity()
            .unwrap();
        assert_eq!(told.named, named);
    }
}

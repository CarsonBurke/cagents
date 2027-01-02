use std::{path::PathBuf, sync::Arc};

use super::*;
use cagents::{
    agent_execution::{Lineage, Origin},
    model::{AgentId, ChannelId, TerminalId},
    workspace_model::{ModelChannel, ModelProject, NavigationItem, NavigationOrder},
};

fn unnamed(_: &Path, checkout: &Path) -> String {
    panic!("no worktree to name, but asked for {}", checkout.display())
}

/// Names a linked checkout by its directory, as Git would with no branch.
fn by_directory(_: &Path, checkout: &Path) -> String {
    checkout.file_name().unwrap().to_string_lossy().into_owned()
}

fn text(id: &str, body: &str) -> chat::Item {
    chat::Item {
        id: id.into(),
        role: chat::Role::Assistant,
        content: chat::ItemContent::Text {
            text: body.into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
        started_at: Some(1),
        at: Some(1),
    }
}

fn command(id: &str, output: &str) -> chat::Item {
    chat::Item {
        id: id.into(),
        role: chat::Role::Assistant,
        content: chat::ItemContent::Command {
            label: "the tests".into(),
            command: "cargo test".into(),
            working_directory: "/home/person/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Running,
            exit_code: None,
            duration_ms: None,
            output: output.into(),
        },
        started_at: Some(1),
        at: Some(1),
    }
}

/// A conversation in `/home/person/project`, on a computer whose home is
/// `/home/person`.
fn place() -> Place {
    Place {
        directory: "/home/person/project".into(),
        home: Some("/home/person".into()),
    }
}

fn snapshot(items: Vec<chat::Item>) -> chat::Snapshot {
    chat::Snapshot {
        generation: 1,
        items: items.into_iter().map(Arc::new).collect(),
        ready: true,
        ..chat::Snapshot::default()
    }
}

#[test]
fn an_unloaded_codex_child_does_not_count_as_live_mobile_work() {
    let child = |id: &str, detail: &str| chat::Subagent {
        id: id.into(),
        kind: "agent".into(),
        description: String::new(),
        status: chat::ToolStatus::Running,
        model: None,
        waiting: false,
        detail: detail.into(),
        background: true,
        items: Vec::new(),
    };
    let mut snapshot = snapshot(Vec::new());
    snapshot.subagents = vec![
        child("listed", chat::UNLOADED_CHILD_RUNNING),
        child("settled", chat::UNLOADED_CHILD),
        child("followed", ""),
    ];
    snapshot.subagents[1].status = chat::ToolStatus::Succeeded;
    let state = conversation_state(&snapshot);
    assert_eq!(state.subagents.len(), 1);
    assert_eq!(state.subagents[0].id, "followed");
    assert_eq!(state.subagents[0].status, api::ToolStatus::Running);
}

#[test]
fn a_plan_is_put_away_as_on_the_desktop() {
    use chat::PlanState::{Active, Done};
    let mut snapshot = snapshot(Vec::new());
    let mut steps = |states: &[chat::PlanState], turn, busy| {
        snapshot.plan = states
            .iter()
            .map(|status| chat::PlanStep {
                text: "Fix it".into(),
                status: *status,
            })
            .collect();
        snapshot.plan_turn = Some(1);
        snapshot.turn_generation = turn;
        snapshot.busy = busy;
        conversation_state(&snapshot).plan.len()
    };
    assert_eq!(steps(&[Done, Done], 1, false), 2, "through its own turn");
    assert_eq!(
        steps(&[Done, Done], 2, true),
        0,
        "finished before this turn"
    );
    assert_eq!(steps(&[Done, Active], 2, true), 2, "may be taken up again");
    assert_eq!(steps(&[Done, Active], 2, false), 0, "wasn't taken up");

    // A plan whose turn isn't known shows.
    snapshot.plan_turn = None;
    assert_eq!(conversation_state(&snapshot).plan.len(), 2);
}

#[test]
fn a_watch_starts_with_everything_and_then_streams_text_as_appends() {
    let mut mirror = Mirror::new(cagents::agent::Provider::Claude, place(), true);
    let first = mirror
        .update("s", &snapshot(vec![text("a", "Hello")]), true)
        .unwrap();
    assert!(first.reset);
    assert_eq!(first.order.as_deref(), Some(&["a".to_owned()][..]));
    assert_eq!(first.items.len(), 1);
    assert!(first.appends.is_empty());

    // An emoji is two UTF-16 code units, which is what a Kotlin string counts.
    let mut grown = text("a", "Hello 👋 there");
    grown.at = Some(2);
    let mut next = snapshot(vec![grown]);
    next.busy = true;
    let streamed = mirror.update("s", &next, false).unwrap();
    assert!(!streamed.reset);
    assert_eq!(streamed.order, None);
    assert!(streamed.items.is_empty());
    assert_eq!(
        streamed.appends,
        vec![api::TextAppend {
            id: "a".into(),
            offset: 5,
            text: " 👋 there".into(),
            at: Some(2),
        }]
    );
    assert!(streamed.state.busy);

    let mut more = text("a", "Hello 👋 there!");
    more.at = Some(3);
    let mut next = snapshot(vec![more]);
    next.busy = true;
    let streamed = mirror.update("s", &next, false).unwrap();
    assert_eq!(
        streamed.appends[0].offset,
        "Hello 👋 there".encode_utf16().count() as u64
    );
    assert_eq!(streamed.appends[0].text, "!");
}

#[test]
fn an_expired_login_says_where_to_sign_in_without_terminal_commands() {
    let report = chat::failure::claude_error_report(
        "authentication_failed",
        "Failed to authenticate: this login reached its time limit and cannot be renewed. Run \
         `claude auth login` to sign in again.",
    );
    let shown = |provider, error: &str| {
        let mut failed = snapshot(Vec::new());
        failed.error = Some(error.into());
        Mirror::new(provider, place(), true)
            .update("s", &failed, true)
            .unwrap()
            .state
            .error
            .unwrap()
    };
    assert_eq!(
        shown(cagents::agent::Provider::Claude, &report),
        "Claude sign-in expired. Sign in to the account on your computer to continue."
    );
    assert_eq!(
        shown(cagents::agent::Provider::Claude, "The model is overloaded"),
        "The model is overloaded"
    );
    assert_eq!(
        shown(
            cagents::agent::Provider::Codex,
            "Your access token could not be refreshed. Please log out and sign in again."
        ),
        "Codex sign-in is no longer valid. Sign in to the account on your computer to continue."
    );
    // A tool's refusal is not the account's.
    let refused = "The server answered 401 Unauthorized";
    assert_eq!(shown(cagents::agent::Provider::Codex, refused), refused);

    // The transcript has the same report, in the terminal's words.
    let mut said = text("refused", chat::failure::reported_text(&report));
    assert!(chat::failure::mark_provider_error(
        cagents::agent::Provider::Claude,
        &mut said
    ));
    let update = Mirror::new(cagents::agent::Provider::Claude, place(), true)
        .update("s", &snapshot(vec![said]), true)
        .unwrap();
    let api::ItemBody::Delivery { body, .. } = &update.items[0].body else {
        panic!("a report")
    };
    assert_eq!(body, "Claude sign-in expired.");
}

#[test]
fn a_resume_notice_stays_at_the_handoff_and_is_sent_only_once() {
    let mut mirror = Mirror::new(Provider::Codex, place(), false);
    let mut held = snapshot(vec![text("earlier", "Previous reply")]);
    let mut earlier = snapshot(vec![text("older", "First reply")]);
    earlier.has_later = true;
    mirror.update("chat", &earlier, true).unwrap();
    let reason = "Queued messages moved to the draft on the computer.";
    mirror.resumed(Some(reason.into()));
    assert!(mirror.update("chat", &earlier, false).is_none());
    let notice = mirror.update("chat", &held, false).unwrap();
    assert_eq!(notice.order.unwrap(), ["earlier", "cagents:resume-note"]);
    assert!(matches!(
        &notice.items[1..],
        [api::Item { role: api::Role::System, body: api::ItemBody::Text { text, .. }, .. }] if text == reason
    ));
    assert!(mirror.update("chat", &held, false).is_none());
    held.items.push(Arc::new(text("later", "Next reply")));
    let next = mirror.update("chat", &held, false).unwrap();
    assert_eq!(
        next.order.unwrap(),
        ["earlier", "cagents:resume-note", "later"]
    );
    assert_eq!(next.items.len(), 1);
    assert_eq!(next.items[0].id, "later");
}

#[test]
fn a_claude_failure_reads_the_same_in_its_item_and_the_error() {
    use cagents::agent::Provider;
    let shown = |code: &str, words: &str| {
        let mut said = text("failed", words);
        assert!(chat::failure::mark_provider_error(
            Provider::Claude,
            &mut said
        ));
        let mut mirror = Mirror::new(Provider::Claude, place(), true);
        // The item comes first; the publication with the error shares it.
        let before = snapshot(vec![said]);
        mirror.update("s", &before, true).unwrap();
        let mut failed = before.clone();
        failed.generation += 1;
        failed.error = Some(chat::failure::claude_error_report(code, words));
        let update = mirror.update("s", &failed, false).unwrap();
        // A phone that starts following now is told the same.
        let whole = mirror.update("s", &failed, true).unwrap();
        let api::ItemBody::Delivery { body, .. } = &whole.items[0].body else {
            panic!("a report")
        };
        assert_eq!(update.state.error, whole.state.error);
        (body.clone(), whole.state.error.unwrap(), update.items.len())
    };
    let limit = "You've hit your limit";
    assert_eq!(
        shown("rate_limit", limit),
        (limit.into(), limit.into(), 0),
        "the code isn't for reading"
    );
    // Only the code says that this key came from the environment, or that
    // these words refuse a login at all.
    for (code, words, summary) in [
        (
            "authentication_failed",
            "Something new about this login",
            "Claude sign-in is no longer valid.",
        ),
        (
            "external_authentication_failed",
            "Failed to authenticate. API Error: 401 Invalid authentication credentials",
            "Claude refused the key or token it was given.",
        ),
    ] {
        let (body, error, sent) = shown(code, words);
        assert_eq!(body, summary);
        assert!(error.starts_with(summary), "{error}");
        assert_eq!(sent, 1, "the item is worded again");
    }
}

#[test]
fn a_codex_failure_is_told_without_the_code_above_its_words() {
    use cagents::agent::Provider;
    let words = "Your workspace is out of credits. Add credits to continue.";
    let report =
        chat::failure::codex_error_report(chat::failure::CodexErrorCode::UsageLimit, words.into());
    assert_ne!(report, words);
    let mut said = text("failed", &report);
    assert!(chat::failure::mark_provider_error(
        Provider::Codex,
        &mut said
    ));
    // The same words from the person are theirs, whatever they begin with.
    let mut failed = snapshot(vec![said, text("quoted", &report)]);
    failed.error = Some(report.clone());
    let update = Mirror::new(Provider::Codex, place(), true)
        .update("s", &failed, true)
        .unwrap();
    assert_eq!(update.state.error.as_deref(), Some(words));
    let api::ItemBody::Delivery { body, .. } = &update.items[0].body else {
        panic!("a report")
    };
    assert_eq!(body, words);
    let api::ItemBody::Text { text, .. } = &update.items[1].body else {
        panic!("a message")
    };
    assert_eq!(text, &report);
}

/// The item gives way to the error on the phone, which knows it by its words.
#[test]
fn a_providers_error_is_named_on_the_phone_as_on_the_desktop() {
    use cagents::agent::Provider;
    let said = |provider, words: &str, error: &str| {
        let mut item = text("failed", words);
        assert!(chat::failure::mark_provider_error(provider, &mut item));
        let mut failed = snapshot(vec![item]);
        failed.error = Some(error.into());
        let update = Mirror::new(provider, place(), true)
            .update("s", &failed, true)
            .unwrap();
        let api::ItemBody::Delivery { body, .. } = &update.items[0].body else {
            panic!("a report")
        };
        (update.state.error.unwrap(), body.clone())
    };
    for (provider, words, shown) in [
        (
            Provider::Codex,
            "stream disconnected before completion: Request blocked.",
            "Codex's service refused to answer.",
        ),
        (
            Provider::Codex,
            "This request has been flagged for possible cybersecurity risk.",
            "Codex's service refused to answer. This request has been flagged for possible cybersecurity risk.",
        ),
        (Provider::Codex, "", "Codex stopped with an error"),
        (
            Provider::Codex,
            "Unhandled frame 0x1f in decoder",
            "Codex stopped with an error: Unhandled frame 0x1f in decoder",
        ),
        (
            Provider::Omp,
            "Unhandled frame 0x1f in decoder",
            "Oh My Pi stopped with an error: Unhandled frame 0x1f in decoder",
        ),
        (
            Provider::Claude,
            "The model declined this one.",
            "The model declined this one.",
        ),
    ] {
        let both = (shown.to_owned(), shown.to_owned());
        assert_eq!(said(provider, words, words), both);
        // What the daemon says of the permission mode stays below it.
        let notice = chat::failure::MODE_UNTAKEN;
        let (error, item) = said(provider, words, &format!("{words}\n{notice}"));
        assert_eq!(error, format!("{shown}\n{notice}"));
        assert_eq!(item, shown);
    }
    // One about something else keeps its own words.
    let (error, _) = said(
        Provider::Codex,
        "Unhandled frame",
        "Couldn't rename the chat",
    );
    assert_eq!(error, "Couldn't rename the chat");
}

#[test]
fn nothing_is_sent_when_nothing_the_phone_shows_changed() {
    let mut mirror = Mirror::new(cagents::agent::Provider::Claude, place(), true);
    let held = snapshot(vec![text("a", "Hello")]);
    mirror.update("s", &held, true).unwrap();
    let mut republished = held.clone();
    republished.generation = 2;
    assert_eq!(mirror.update("s", &republished, false), None);
}

#[test]
fn a_turn_that_ends_after_its_last_text_is_sent_as_idle() {
    let mut mirror = Mirror::new(cagents::agent::Provider::Claude, place(), true);
    let mut streaming = snapshot(vec![text("a", "The answer")]);
    streaming.busy = true;
    mirror.update("s", &streaming, true).unwrap();
    // The provider's result adds no text: only the turn's state changes.
    let mut ended = streaming.clone();
    ended.generation += 1;
    ended.busy = false;
    let update = mirror.update("s", &ended, false).unwrap();
    assert!(update.items.is_empty() && update.appends.is_empty());
    assert_eq!(update.order, None);
    assert!(!update.state.busy);
    assert_eq!(update.state.activity, api::Activity::Idle);
}

#[test]
fn new_items_and_rewritten_ones_are_sent_whole_with_the_new_order() {
    let mut mirror = Mirror::new(cagents::agent::Provider::Claude, place(), true);
    mirror
        .update("s", &snapshot(vec![text("a", "Hello")]), true)
        .unwrap();
    let update = mirror
        .update(
            "s",
            &snapshot(vec![text("a", "Goodbye"), command("b", "running")]),
            false,
        )
        .unwrap();
    assert_eq!(
        update.order,
        Some(vec!["a".to_owned(), "b".to_owned()]),
        "a new item changes the order"
    );
    let ids: Vec<_> = update.items.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, ["a", "b"], "a rewrite isn't an append");
    assert!(update.appends.is_empty());
}

#[test]
fn long_tool_output_keeps_its_end() {
    let output = format!("{}é\nok: 12 passed", "x".repeat(OUTPUT_TAIL_BYTES));
    let api::ItemBody::Command {
        output: sent,
        clipped,
        ..
    } = item(&command("b", &output), &place()).body
    else {
        panic!("a command stays a command");
    };
    assert!(clipped);
    assert!(sent.ends_with("ok: 12 passed"));
    assert!(sent.len() <= OUTPUT_TAIL_BYTES);
}

#[test]
fn clipping_never_splits_a_character() {
    let text = "ééééé";
    assert_eq!(tail(text, 3), ("é", true));
    assert_eq!(head(text, 3), ("é", true));
    assert_eq!(head(text, 10), (text, false));
}

#[test]
fn a_file_change_counts_lines_without_the_patch_headers() {
    let change = chat::FileChange {
        path: "src/new.rs".into(),
        kind: chat::ChangeKind::Renamed {
            from: "src/old.rs".into(),
        },
        diff: "--- a/src/old.rs\n+++ b/src/new.rs\n@@ -1,2 +1,2 @@\n-old\n+new\n+added\n same\n"
            .into(),
        lines: chat::LineOrigin::File,
        patch_too_large: false,
    };
    assert_eq!(
        file_change(&change, &place().directory),
        api::FileChange {
            path: "src/new.rs".into(),
            change: api::ChangeKind::Renamed,
            from: Some("src/old.rs".into()),
            added_lines: 2,
            removed_lines: 1,
            preview: vec!["-old".into(), "+new".into(), "+added".into()],
        }
    );
}

#[test]
fn a_pending_approval_reaches_the_phone_with_its_choices() {
    let mut held = snapshot(Vec::new());
    held.waiting = true;
    held.requests = vec![chat::Request {
        kind: chat::RequestKind::Approval,
        id: "r1".into(),
        title: "Run cargo test?".into(),
        description: "cargo test --all".into(),
        fields: Vec::new(),
        actions: vec![
            chat::Choice {
                id: "allow".into(),
                label: "Allow".into(),
                description: String::new(),
            },
            chat::Choice {
                id: "deny".into(),
                label: "Deny".into(),
                description: String::new(),
            },
        ],
        subject: None,
    }];
    let state = conversation_state(&held);
    assert_eq!(state.activity, api::Activity::Waiting);
    assert_eq!(state.requests.len(), 1);
    assert_eq!(state.requests[0].kind, api::RequestKind::Approval);
    let actions: Vec<_> = state.requests[0]
        .actions
        .iter()
        .map(|choice| choice.id.as_str())
        .collect();
    assert_eq!(actions, ["allow", "deny"]);
}

#[test]
fn a_question_says_which_fields_also_take_a_typed_answer() {
    let choice = |label: &str| chat::Choice {
        id: label.into(),
        label: label.into(),
        description: String::new(),
    };
    let field = |id: &str, choices_only: bool| chat::Field {
        id: id.into(),
        label: id.into(),
        description: String::new(),
        choices: vec![choice("Newest"), choice("Oldest")],
        multiple: false,
        secret: false,
        initial: String::new(),
        choices_only,
    };
    let mut held = snapshot(Vec::new());
    held.requests = vec![chat::Request {
        kind: chat::RequestKind::Question,
        id: "q1".into(),
        title: String::new(),
        description: String::new(),
        fields: vec![field("open", false), field("closed", true)],
        actions: vec![choice("allow")],
        subject: None,
    }];
    let state = conversation_state(&held);
    let fields: Vec<_> = state.requests[0]
        .fields
        .iter()
        .map(|field| (field.id.as_str(), field.choices_only))
        .collect();
    assert_eq!(fields, [("open", false), ("closed", true)]);
}

#[test]
fn a_note_to_the_agent_rides_on_deny_rather_than_reaching_the_phone_as_a_field() {
    let choice = |id: &str| chat::Choice {
        id: id.into(),
        label: id.into(),
        description: String::new(),
    };
    let approval = |fields: Vec<chat::Field>| chat::Request {
        kind: chat::RequestKind::Approval,
        id: "a1".into(),
        title: "Claude: Bash".into(),
        description: String::new(),
        fields,
        actions: vec![choice("allow"), choice(chat::DENY)],
        subject: None,
    };
    let note = chat::Field {
        id: chat::DENIAL_NOTE.into(),
        label: "Note to Claude".into(),
        description: String::new(),
        choices: Vec::new(),
        multiple: false,
        secret: false,
        initial: String::new(),
        choices_only: false,
    };
    let mut held = snapshot(Vec::new());
    held.requests = vec![approval(vec![note]), approval(Vec::new())];
    let state = conversation_state(&held);
    let noted = |request: &api::PendingRequest| {
        request
            .actions
            .iter()
            .map(|action| (action.id.clone(), action.note))
            .collect::<Vec<_>>()
    };
    assert!(state.requests[0].fields.is_empty());
    assert_eq!(
        noted(&state.requests[0]),
        [("allow".to_owned(), false), ("deny".to_owned(), true)]
    );
    assert_eq!(
        noted(&state.requests[1]),
        [("allow".to_owned(), false), ("deny".to_owned(), false)],
        "a provider that takes no note offers none"
    );
}

/// How a released phone app sorts an answer: by the words in its ID and label.
fn sorted_by_words(answer: &api::Choice) -> &'static str {
    let mentions = |words: &[&str]| {
        [&answer.id, &answer.label]
            .iter()
            .any(|text| words.iter().any(|word| text.to_lowercase().contains(word)))
    };
    if mentions(&["deny", "decline", "reject", "cancel", "abort"]) {
        "refuses"
    } else if mentions(&["session", "always", "every", "remember"]) {
        "lasts"
    } else {
        "once"
    }
}

/// `actions`, each an ID, a label and a description, as the phone gets them.
fn answers_to(actions: &[(&str, &str, &str)]) -> Vec<api::Choice> {
    let mut held = snapshot(Vec::new());
    held.requests = vec![chat::Request {
        kind: chat::RequestKind::Approval,
        id: "a1".into(),
        title: "Command approval".into(),
        description: String::new(),
        fields: Vec::new(),
        actions: actions
            .iter()
            .map(|(id, label, description)| chat::Choice {
                id: (*id).into(),
                label: (*label).into(),
                description: (*description).into(),
            })
            .collect(),
        subject: None,
    }];
    conversation_state(&held).requests.remove(0).actions
}

/// The phone tells what an answer grants by its label, in the words it was
/// released with.
#[test]
fn the_phone_reads_what_an_answer_grants_from_its_label() {
    for (id, desktop, phone, sorted) in [
        (
            "approve:bypassPermissions",
            "Approve",
            "Approve and bypass permissions",
            "once",
        ),
        (
            "approve:manual",
            "Approve",
            "Approve and ask before edits",
            "once",
        ),
        (
            "decision-1",
            "Always allow \u{201c}git push\u{201d}",
            "Allow and remember \u{201c}git push\u{201d}",
            "lasts",
        ),
        (
            "decision-1",
            "Always deny cancel.example",
            "Deny and remember cancel.example",
            "refuses",
        ),
        ("decision-2", "Always deny", "Deny and remember", "refuses"),
        (
            "decision-1",
            "Allow in this chat",
            "Allow in this chat session",
            "lasts",
        ),
        (
            "decision-1",
            "Allow these 3 files in this chat",
            "Allow these 3 files in this chat session",
            "lasts",
        ),
        (
            "accept",
            "Allow this folder in this chat",
            "Allow this folder in this chat session",
            "lasts",
        ),
        (
            "decision-1",
            "Allow in this chat (2)",
            "Allow in this chat session (2)",
            "lasts",
        ),
        ("allow", "Allow once", "Allow once", "once"),
    ] {
        let answer = answers_to(&[(id, desktop, "What it covers.")]).remove(0);
        assert_eq!(answer.label, phone);
        assert_eq!(answer.description, "What it covers.");
        assert_eq!(sorted_by_words(&answer), sorted, "{phone}");
    }
}

/// A rule can hold a word for refusing. Allowing it for good still reads as
/// allowing, and the description says which rule it is.
#[test]
fn a_remembered_rule_reads_as_allowed_whatever_words_it_holds() {
    let whole = "git rebase --abort --quiet --no-autostash --no-verify origin/release";
    let answers = answers_to(&[
        ("decision-0", "Allow once", ""),
        (
            "decision-1",
            "Always allow \u{201c}git rebase --abort\u{201d}",
            "Allows every command that starts with git rebase --abort to run.",
        ),
        (
            "decision-2",
            "Always allow \u{201c}git rebase --abort -\u{2026}erify origin/release\u{201d} (1)",
            &format!("Allows every command that starts with {whole} to run."),
        ),
        (
            "decision-3",
            "Always allow Reject.example",
            "Allows network access to Reject.example.",
        ),
        ("decision-4", "Decline", ""),
    ]);
    let labels: Vec<_> = answers.iter().map(|answer| answer.label.as_str()).collect();
    assert_eq!(
        labels,
        [
            "Allow once",
            "Allow and remember",
            "Allow and remember (2)",
            "Allow and remember (3)",
            "Decline",
        ]
    );
    let sorted: Vec<_> = answers.iter().map(sorted_by_words).collect();
    assert_eq!(sorted, ["once", "lasts", "lasts", "lasts", "refuses"]);
    assert_eq!(
        answers[1].description,
        "Allows every command that starts with git rebase --abort to run."
    );
    assert!(answers[2].description.contains(whole));

    // One that already has the next number keeps it.
    let named = "Allows every command that starts with git merge --abort to run.";
    let numbered: Vec<_> = answers_to(&[
        ("decision-0", "Always allow git merge --abort", named),
        ("decision-1", "Always allow git merge --abort", named),
        ("decision-2", "Always allow (2)", "Allows something else."),
    ])
    .into_iter()
    .map(|answer| answer.label)
    .collect();
    assert_eq!(
        numbered,
        [
            "Allow and remember",
            "Allow and remember (3)",
            "Allow and remember (2)"
        ]
    );

    // An agent that names the rule only in the answer's own words.
    let unsaid = answers_to(&[(
        "remember",
        "Always allow git merge --abort",
        chat::ACP_LASTING_DESCRIPTION,
    )])
    .remove(0);
    assert_eq!(unsaid.label, "Allow and remember");
    assert_eq!(sorted_by_words(&unsaid), "lasts");
    assert_eq!(
        unsaid.description,
        "Always allow git merge --abort. Remembered after this request"
    );
}

/// An answer that may last is never read as one for this request alone, which
/// the phone could offer first and without its terms.
#[test]
fn an_answer_that_may_last_says_so() {
    for (id, label, description, phone, sorted) in [
        (
            "keep",
            "Yes, and don't ask again for git",
            chat::ACP_LASTING_DESCRIPTION,
            "Yes, and don't ask again for git (remembered)",
            "lasts",
        ),
        (
            "decision-1",
            "Accept with file policy",
            "Writes in /srv.",
            "Accept with file policy (may be remembered)",
            "lasts",
        ),
        (
            "other",
            "Go on",
            chat::subject::UNKNOWN_ANSWER,
            "Go on (may be remembered)",
            "lasts",
        ),
        (
            "decision-2",
            "Decline with reason",
            "No.",
            "Decline with reason",
            "refuses",
        ),
        ("go", "Yes", chat::ACP_ALLOW_ONCE_DESCRIPTION, "Yes", "once"),
    ] {
        let answer = answers_to(&[(id, label, description)]).remove(0);
        assert_eq!(answer.label, phone);
        assert_eq!(sorted_by_words(&answer), sorted, "{phone}");
    }
}

/// The phone lays an approval out from its parts, and offers a main answer
/// only for one it can show whole.
#[test]
fn an_approval_reaches_the_phone_in_parts() {
    let choice = |id: &str| chat::Choice {
        id: id.into(),
        label: id.into(),
        description: String::new(),
    };
    let change = |path: &str, patch_too_large| chat::FileChange {
        lines: chat::LineOrigin::File,
        path: path.into(),
        kind: chat::ChangeKind::Updated,
        diff: if patch_too_large {
            String::new()
        } else {
            "@@ -1 +1 @@\n-old\n+new\n".into()
        },
        patch_too_large,
    };
    let approval = |changes: Vec<chat::FileChange>, unshown: &str| chat::Request {
        kind: chat::RequestKind::Approval,
        id: "a1".into(),
        title: "File change approval".into(),
        description: "Fix\u{202e} it".into(),
        fields: Vec::new(),
        actions: vec![choice("decision-0"), choice("decision-1")],
        subject: Some(Box::new(chat::Subject {
            heading: "Codex wants to edit a file".into(),
            reason: "Fix\u{202e} it".into(),
            literal: "printf 'a\u{202e}b'\nWorking directory: /fake".into(),
            changes,
            notes: vec!["This replaces the whole file.".into()],
            details: vec![chat::subject::Detail {
                label: "Folder".into(),
                value: "/srv/app".into(),
            }],
            unshown: unshown.into(),
            allows: Some("decision-0".into()),
            refuses: Some("decision-1".into()),
            ..chat::Subject::default()
        })),
    };
    let mut held = snapshot(Vec::new());
    let hidden = chat::Request {
        kind: chat::RequestKind::Plan,
        title: "Plan\u{200b}".into(),
        actions: vec![chat::Choice {
            label: "Yes\u{202e}".into(),
            ..choice("yes")
        }],
        ..approval(Vec::new(), "")
    };
    held.requests = vec![hidden];
    let shown = conversation_state(&held).requests.remove(0);
    assert_eq!(shown.title, "Plan\\u{200b}");
    assert_eq!(shown.description, "Fix\\u{202e} it");
    assert_eq!(shown.actions[0].label, "Yes\\u{202e}");
    held.requests = vec![
        approval(vec![change("src/__init__.py", false)], ""),
        approval(vec![change("src/lock.json", true)], ""),
        approval(
            Vec::new(),
            "Codex didn\u{2019}t say what it wants to change.",
        ),
        chat::Request {
            subject: None,
            ..approval(Vec::new(), "")
        },
    ];
    let requests = conversation_state(&held).requests;
    let parts = |index: usize| requests[index].parts.clone().expect("parts");
    assert_eq!(
        parts(0),
        api::RequestParts {
            heading: "Codex wants to edit a file".into(),
            reason: "Fix\\u{202e} it".into(),
            literal: "printf 'a\\u{202e}b'\nWorking directory: /fake".into(),
            files: vec!["src/__init__.py".into()],
            notes: vec!["This replaces the whole file.".into()],
            details: vec![api::RequestDetail {
                label: "Folder".into(),
                value: "/srv/app".into(),
            }],
            unshown: String::new(),
            allows: Some("decision-0".into()),
            main: Some("decision-0".into()),
            refuses: Some("decision-1".into()),
        }
    );
    assert_eq!(requests[0].description, "Fix\\u{202e} it");
    assert!(!parts(1).unshown.is_empty(), "a patch too large to carry");
    assert_eq!(parts(1).main, None);
    assert_eq!(parts(1).allows.as_deref(), Some("decision-0"));
    assert_eq!(
        parts(2).unshown,
        "Codex didn\u{2019}t say what it wants to change."
    );
    assert_eq!(parts(2).main, None);
    assert_eq!(requests[3].parts, None, "its source doesn't say");
}

#[test]
fn delegated_sessions_show_their_owners() {
    let id = TerminalId::new();
    let owner = Lineage(TerminalId::new());
    let agent = AgentId::new();
    let member = directory::Member {
        session: directory::Entry {
            id,
            surface: directory::Surface::Chat,
            provider: Some(Provider::Codex),
            title: Some("Fix the build".into()),
            channel: None,
            view_scope: None,
            channel_repository: None,
            lineage_channel: None,
            state: ActivityState::Working,
            directory: Some("/home/person/project".into()),
            worktree: None,
            project: None,
            project_name: Some("project".into()),
            delegation: Some(directory::Delegation {
                agent,
                owner: directory::Owner::from(&Origin::Child { parent: owner }),
                run: None,
                run_state: Some(State::Running),
            }),
            relation: directory::Relation::Peer,
            lineage: Lineage(id),
        },
        exited: false,
        failure: None,
        active_at: Some(42),
        limit: Some(directory::UsageLimit {
            summary: "Codex weekly limit reached".into(),
            reset: Some("Monday".into()),
            resets_at: Some(1_700_000_000),
        }),
        account: None,
        cache: None,
        context: None,
        request: None,
        background: None,
        standing: None,
    };
    let translated = session(&member, None, None, &mut unnamed);
    assert_eq!(translated.id, id.to_string());
    assert_eq!(translated.provider.as_deref(), Some("codex"));
    assert_eq!(translated.activity, api::Activity::Working);
    assert!(translated.watchable);
    assert_eq!(
        translated.limit,
        Some(api::SessionLimit {
            resets_at: Some(1_700_000_000_000),
            reset: Some("Monday".into()),
            goes_on: false,
        })
    );
    assert_eq!(
        translated.agent,
        Some(api::Agent {
            id: agent.to_string(),
            owner: api::AgentOwner::Session,
            owner_lineage: Some(owner.to_string()),
            run: Some(api::RunState::Running),
        })
    );
    assert_eq!(translated.title.as_deref(), Some("Fix the build"));
}

/// The phone's few states stand, so an older app reads them: an agent whose
/// work waits for its build works, one that finished and left a server up is
/// idle. What goes on is said beside them.
#[test]
fn what_an_agent_left_running_is_said_beside_a_state_every_phone_knows() {
    use cagents::agent::background::{Task, Tasks};
    let mut snapshot = chat::Snapshot {
        ready: true,
        left_running: Tasks::new([Task::new(None, "npm run dev", true)]),
        ..Default::default()
    };
    let says = |snapshot: &chat::Snapshot| {
        let state = conversation_state(snapshot);
        (state.activity, state.background)
    };
    assert_eq!(
        says(&snapshot),
        (
            api::Activity::Idle,
            Some("A background command is still running: npm run dev".into())
        )
    );
    snapshot.busy = true;
    snapshot.detail = chat::WAITING_ON_BACKGROUND_WORK.into();
    assert_eq!(
        says(&snapshot),
        (
            api::Activity::Working,
            Some("Waiting for a background command: npm run dev".into())
        )
    );
    snapshot.detail = "Working".into();
    assert_eq!(says(&snapshot), (api::Activity::Working, None));
    snapshot = chat::Snapshot {
        ready: true,
        ..Default::default()
    };
    assert_eq!(says(&snapshot), (api::Activity::Idle, None));
    // A phone that knows more states is told which this is.
    snapshot = chat::Snapshot {
        ready: true,
        left_running: Tasks::new([Task::new(None, "npm run dev", true)]),
        ..Default::default()
    };
    let standing = |snapshot: &chat::Snapshot| conversation_state(snapshot).standing;
    assert_eq!(standing(&snapshot), Some(api::Standing::LeftRunning));
    snapshot.busy = true;
    snapshot.detail = chat::WAITING_ON_BACKGROUND_WORK.into();
    assert_eq!(standing(&snapshot), Some(api::Standing::Background));
    snapshot.detail = "Working".into();
    assert_eq!(standing(&snapshot), None);
    // One that finished and runs again by itself says that.
    let scheduled = background(ActivityState::Scheduled, Some(&Background::default()));
    assert_eq!(scheduled.as_deref(), Some("Runs again by itself"));
}

#[test]
fn a_session_names_its_place_and_what_it_waits_for() {
    let channel = ChannelId::new();
    let id = TerminalId::new();
    let mut member = directory::Member {
        session: directory::Entry {
            id,
            surface: directory::Surface::Terminal,
            provider: Some(Provider::Claude),
            title: None,
            channel: Some(channel),
            view_scope: None,
            channel_repository: Some("/home/person/project".into()),
            lineage_channel: None,
            state: ActivityState::Question,
            directory: Some("/home/person/project-wt/fix/src".into()),
            worktree: Some("/home/person/project-wt/fix".into()),
            project: Some("/home/person/project".into()),
            project_name: Some("project".into()),
            delegation: None,
            relation: directory::Relation::Peer,
            lineage: Lineage(id),
        },
        exited: false,
        failure: None,
        active_at: None,
        limit: None,
        account: None,
        cache: None,
        context: None,
        request: None,
        background: None,
        standing: None,
    };
    let translated = session(&member, None, None, &mut by_directory);
    assert_eq!(
        translated.project_id.as_deref(),
        Some("/home/person/project")
    );
    assert_eq!(translated.channel, Some(channel.to_string()));
    assert_eq!(translated.worktree.as_deref(), Some("fix"));
    assert_eq!(translated.activity, api::Activity::Waiting);
    assert_eq!(translated.waiting_for, Some(api::WaitingFor::Question));

    // The main checkout goes unnamed, and a wait the provider doesn't name
    // says only that it waits.
    member.session.worktree = Some("/home/person/project".into());
    member.session.state = ActivityState::Waiting;
    let translated = session(&member, None, None, &mut unnamed);
    assert_eq!(translated.worktree, None);
    assert_eq!(translated.activity, api::Activity::Waiting);
    assert_eq!(translated.waiting_for, None);
    assert_eq!(translated.request, None);

    // A waiting session says what its request asks; a plan, as the approval
    // the phone answers it as.
    member.session.state = ActivityState::Plan;
    member.request = Some(cagents::chat::RequestSummary {
        kind: cagents::chat::RequestKind::Plan,
        summary: "Move invoices to the new ledger".into(),
        id: "plan-1".into(),
        token: "token-1".into(),
        quick: Vec::new(),
        asked_at_ms: None,
    });
    assert_eq!(
        session(&member, None, None, &mut unnamed).request,
        Some(api::RequestSummary {
            kind: api::RequestKind::Approval,
            summary: "Move invoices to the new ledger".into(),
            id: "plan-1".into(),
            token: "token-1".into(),
            quick: Vec::new(),
        })
    );
    // An approval read whole carries the answers it can take in one tap,
    // each complete.
    member.session.state = ActivityState::Approval;
    member.request = Some(cagents::chat::RequestSummary {
        kind: cagents::chat::RequestKind::Approval,
        summary: "Bash: cargo test".into(),
        id: "toolu_1".into(),
        token: "token-2".into(),
        quick: vec![cagents::chat::QuickAnswer {
            label: "Deny".into(),
            action: "deny".into(),
            answers: vec![cagents::chat::Answer {
                field: cagents::chat::DENIAL_NOTE.into(),
                values: Vec::new(),
            }],
            declines: true,
        }],
        asked_at_ms: None,
    });
    assert_eq!(
        session(&member, None, None, &mut unnamed)
            .request
            .map(|request| request.quick),
        Some(vec![api::QuickAnswer {
            label: "Deny".into(),
            action: "deny".into(),
            answers: vec![api::FieldAnswer {
                field: cagents::chat::DENIAL_NOTE.into(),
                values: Vec::new(),
            }],
            declines: true,
        }])
    );
    member.session.state = ActivityState::Plan;
    // Once it stops waiting, or exits, a summary left behind is not sent.
    member.session.state = ActivityState::Working;
    assert_eq!(session(&member, None, None, &mut unnamed).request, None);
    member.session.state = ActivityState::Plan;
    member.exited = true;
    assert_eq!(session(&member, None, None, &mut unnamed).request, None);
}

#[test]
fn projects_and_channels_follow_the_desktop_sidebar_order() {
    let project = |repository: &str, ordinal| ModelProject {
        repository: repository.into(),
        name: repository.rsplit('/').next().unwrap().into(),
        kind: Default::default(),
        ordinal,
    };
    let channel = |repository: &str, title: &str, ordinal, checkout: Option<&str>| ModelChannel {
        id: ChannelId::new(),
        repository: repository.into(),
        title: title.into(),
        title_source: Default::default(),
        ordinal,
        checkout: checkout.map(PathBuf::from),
        internal: false,
        agent_title: None,
    };
    let old = channel("/p/app", "old", 1, None);
    let arranged = channel("/p/app", "arranged", 2, Some("/p/app-wt/feature"));
    let new = channel("/p/app", "new", 3, None);
    let docs = channel("/p/docs", "docs", 4, None);
    let model = WorkspaceModel {
        projects: vec![
            project("/p/app", 1),
            project("/p/closed", 2),
            project("/p/docs", 3),
        ],
        channels: vec![old.clone(), arranged.clone(), new.clone(), docs.clone()],
        // The person put docs first and moved `arranged` below `old`; `new`
        // came after that arrangement.
        project_order: vec!["/p/docs".into()],
        navigation_orders: vec![NavigationOrder {
            repository: "/p/app".into(),
            items: vec![
                NavigationItem::Worktree("/p/app-wt/feature".into()),
                NavigationItem::Channel(old.id),
                NavigationItem::Channel(arranged.id),
            ],
        }],
        closed_projects: vec!["/p/closed".into()],
        ..WorkspaceModel::default()
    };
    let projects = projects(&model, &mut by_directory);
    let listed = projects
        .iter()
        .map(|project| {
            let channels = project
                .channels
                .iter()
                .map(|channel| (channel.title.as_str(), channel.worktree.as_deref()))
                .collect::<Vec<_>>();
            (project.id.as_str(), project.name.as_str(), channels)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        listed,
        [
            ("/p/docs", "docs", vec![("docs", None)]),
            (
                "/p/app",
                "app",
                vec![("new", None), ("old", None), ("arranged", Some("feature"))]
            ),
        ]
    );
    assert_eq!(projects[1].channels[0].id, new.id.to_string());
}

#[test]
fn a_linked_worktree_is_named_by_its_branch_else_its_directory() {
    let fixture = cagents::workspace_model::CheckoutFixture::new();
    assert_eq!(
        worktree_name(&fixture.repository, &fixture.linked),
        "feature"
    );
    assert_eq!(
        worktree_name(&fixture.repository, Path::new("/nowhere/gone-checkout")),
        "gone-checkout"
    );
}

#[test]
fn only_unacknowledged_notices_reach_the_phone_newest_first() {
    let notice = |acknowledged, preview: &str| notifications::Notice {
        id: uuid::Uuid::new_v4(),
        event: notifications::Event {
            target: notifications::Target::Session(TerminalId::new()),
            source_session: None,
            provider: Some(Provider::Claude),
            directory: None,
            destination: None,
            evidence: notifications::Evidence {
                key: preview.into(),
                kind: notifications::Kind::Waiting,
            },
            content: Some(notifications::Content {
                conversation: "Fix the build".into(),
                preview: preview.into(),
                request: Some(notifications::RequestType::Approval),
            }),
        },
        delivered: true,
        acknowledged,
        window: None,
    };
    let snapshot = notifications::Snapshot {
        notices: vec![
            notice(false, "newer"),
            notice(true, "dismissed"),
            notice(false, "older"),
        ],
        diagnostic: None,
    };
    let sent = notices(&snapshot);
    let previews: Vec<_> = sent
        .iter()
        .map(|notice| notice.preview.as_deref().unwrap())
        .collect();
    assert_eq!(previews, ["newer", "older"]);
    assert_eq!(sent[0].request, Some(api::RequestKind::Approval));
    assert_eq!(sent[0].title, "Agent needs your attention");
    assert!(sent.iter().all(|notice| notice.asks));

    // What only the computer decides says so, for an app that offers a request.
    let mut saved = notice(false, "Save the command “Release notes”");
    saved.event.evidence = notifications::Evidence::saved_request(uuid::Uuid::new_v4());
    let saved = notices(&notifications::Snapshot {
        notices: vec![saved],
        diagnostic: None,
    });
    assert_eq!(
        saved[0].preview.as_deref(),
        Some("Decide on your computer: Save the command “Release notes”")
    );

    let mut question = notice(false, "question");
    question.event.content.as_mut().unwrap().request = Some(notifications::RequestType::Question);
    let mut failed = notice(false, "failed");
    failed.event.evidence.kind = notifications::Kind::Failed;
    failed.event.content = None;
    let mut finished = notice(false, "done");
    finished.event.evidence.kind = notifications::Kind::Succeeded;
    finished.event.content = None;
    let outcomes = notices(&notifications::Snapshot {
        notices: vec![question, failed, finished],
        diagnostic: None,
    });
    assert_eq!(outcomes[0].kind, api::NoticeKind::Waiting);
    assert_eq!(outcomes[0].request, Some(api::RequestKind::Question));
    assert_eq!(outcomes[1].kind, api::NoticeKind::Failed);
    assert_eq!(outcomes[2].kind, api::NoticeKind::Succeeded);
    assert!(outcomes[0].asks);
    assert!(outcomes[1..].iter().all(|notice| !notice.asks));
    assert!(outcomes[1..].iter().all(|notice| notice.preview.is_none()));
}

#[test]
fn tool_preview_flags_distinguish_clipped_input_and_output() {
    let make_tool = |input: String, output: String| chat::Item {
        id: "tool".into(),
        role: chat::Role::Assistant,
        content: chat::ItemContent::Tool {
            name: "Build".into(),
            input,
            output,
            status: chat::ToolStatus::Running,
        },
        at: None,
        started_at: None,
    };
    let long_input = make_tool("args".repeat(INPUT_HEAD_BYTES), "ok".into());
    assert!(matches!(
        item(&long_input, &place()).body,
        api::ItemBody::Tool {
            clipped: true,
            output_clipped: false,
            ..
        }
    ));
    let long_output = make_tool("args".into(), "output".repeat(OUTPUT_TAIL_BYTES));
    assert!(matches!(
        item(&long_output, &place()).body,
        api::ItemBody::Tool {
            clipped: true,
            output_clipped: true,
            ..
        }
    ));
}

#[test]
fn the_catalog_names_permission_modes_as_the_desktop_does_and_omits_what_cant_be_chosen() {
    let mut snapshot = snapshot(Vec::new());
    snapshot.capabilities.permission_modes = vec!["default".into(), "bypassPermissions".into()];
    snapshot.models = vec![chat::Model {
        id: "opus".into(),
        label: "Opus".into(),
        reasoning: vec!["low".into()],
    }];
    snapshot.commands = vec![chat::SlashCommand {
        name: "/review".into(),
        description: "Review".into(),
    }];
    let catalog = catalog(&snapshot, cagents::agent::Provider::Antigravity);
    assert!(
        catalog.models.is_empty(),
        "the provider doesn't let the model change"
    );
    assert_eq!(catalog.permission_modes[1].label, "Always proceed");
    assert_eq!(catalog.permission_modes[0].label, "Ask before edits");
    assert_eq!(catalog.commands[0].name, "review");

    snapshot.capabilities.model_selection = true;
    let catalog = super::catalog(&snapshot, cagents::agent::Provider::Claude);
    assert_eq!(catalog.models[0].id, "opus");
    assert_eq!(
        catalog.models[0].reasoning,
        ["low"],
        "a model's levels, whether or not the current model has any"
    );
}

#[test]
fn the_catalog_marks_dated_models_that_repeat_an_alias_under_one_name() {
    let mut snapshot = snapshot(Vec::new());
    snapshot.capabilities.model_selection = true;
    snapshot.models = vec![
        chat::Model {
            id: "anthropic/claude-opus-4-5".into(),
            label: "Claude Opus 4.5".into(),
            reasoning: vec!["low".into(), "high".into()],
        },
        chat::Model {
            id: "anthropic/claude-opus-4-5-20251101".into(),
            label: "Claude Opus 4.5".into(),
            reasoning: vec!["low".into(), "high".into()],
        },
        chat::Model {
            id: "anthropic/claude-opus-4-1".into(),
            label: "Claude Opus 4.1".into(),
            reasoning: Vec::new(),
        },
        chat::Model {
            id: "anthropic/claude-opus-4-1-20250805".into(),
            label: "Claude 4.1 Opus".into(),
            reasoning: Vec::new(),
        },
        chat::Model {
            id: "anthropic/claude-3-opus-20240229".into(),
            label: "Claude Opus 3".into(),
            reasoning: Vec::new(),
        },
    ];
    let catalog = catalog(&snapshot, cagents::agent::Provider::Omp);
    let repeats: Vec<_> = catalog
        .models
        .iter()
        .map(|model| (model.id.as_str(), model.repeats.as_deref()))
        .collect();
    assert_eq!(
        repeats,
        [
            ("anthropic/claude-opus-4-5", None),
            (
                "anthropic/claude-opus-4-5-20251101",
                Some("anthropic/claude-opus-4-5")
            ),
            ("anthropic/claude-opus-4-1", None),
            (
                "anthropic/claude-opus-4-1-20250805",
                Some("anthropic/claude-opus-4-1")
            ),
            ("anthropic/claude-3-opus-20240229", None),
        ]
    );
}

#[test]
fn the_catalog_is_sent_with_a_reset_and_again_only_when_it_changes() {
    let mut mirror = Mirror::new(cagents::agent::Provider::Claude, place(), true);
    let mut held = snapshot(vec![text("a", "Hello")]);
    held.capabilities.permission_modes = vec!["default".into()];
    let first = mirror.update("s", &held, true).unwrap();
    assert_eq!(first.catalog.unwrap().permission_modes.len(), 1);

    let mut streaming = held.clone();
    streaming.items = vec![std::sync::Arc::new(text("a", "Hello there"))];
    let streamed = mirror.update("s", &streaming, false).unwrap();
    assert_eq!(streamed.catalog, None, "streaming text doesn't resend it");

    let mut changed = streaming.clone();
    changed.capabilities.permission_modes.push("plan".into());
    let update = mirror.update("s", &changed, false).unwrap();
    assert_eq!(update.catalog.unwrap().permission_modes.len(), 2);
    assert_eq!(update.items.len() + update.appends.len(), 0);

    let mut learned = changed.clone();
    learned.skills.push(chat::Skill {
        name: "release".into(),
        description: String::new(),
        invocation: "/release".into(),
    });
    let update = mirror.update("s", &learned, false).unwrap();
    assert_eq!(update.catalog.unwrap().skills[0].name, "release");
    assert_eq!(mirror.update("s", &learned, false), None);
}

/// The phone ticks the mode chosen, so the one the turn keeps can be tapped to
/// take that back, and says that it still has it.
#[test]
fn a_permission_mode_chosen_during_a_turn_shows_at_once() {
    let provider = cagents::agent::Provider::Codex;
    let mut mirror = Mirror::new(provider, place(), true);
    let mut held = snapshot(Vec::new());
    held.busy = true;
    held.capabilities.permission_modes = vec!["yolo".into(), "readOnly".into()];
    held.permission_mode = Some("yolo".into());
    let first = mirror.update("s", &held, true).unwrap();
    assert_eq!(first.state.permission_mode.as_deref(), Some("yolo"));
    let usual = first.catalog.unwrap().permission_modes;

    held.next_permission_mode = Some("readOnly".into());
    let chosen = mirror.update("s", &held, false).unwrap();
    assert_eq!(chosen.state.permission_mode.as_deref(), Some("readOnly"));
    let modes = chosen.catalog.unwrap().permission_modes;
    assert_eq!(modes[0].description, "In force until this turn ends");
    assert_eq!(modes[1], usual[1]);
    assert_eq!(mirror.update("s", &held, false), None);

    // No mode stands for a turn that was given access, nor for a subagent that
    // keeps it after the turn. The app shows the description as it is.
    let mut given = held.clone();
    given.permission_mode = None;
    let told = mirror.update("s", &given, false).unwrap();
    assert_eq!(told.state.permission_mode.as_deref(), Some("readOnly"));
    let modes = told.catalog.unwrap().permission_modes;
    assert_eq!(modes[0], usual[0]);
    assert_eq!(
        modes[1].description,
        "Work already given access keeps it until it ends."
    );
    given.busy = false;
    assert_eq!(catalog(&given, provider).permission_modes, usual);
    given.subagents = vec![chat::Subagent {
        id: "child".into(),
        kind: "agent".into(),
        description: String::new(),
        status: chat::ToolStatus::Running,
        model: None,
        waiting: false,
        detail: String::new(),
        background: true,
        items: Vec::new(),
    }];
    assert_eq!(catalog(&given, provider).permission_modes, modes);
    // A reported grant can precede the child list. A change of its holder
    // alone also changes the explanation shown by the phone.
    use chat::permission_mode::{GrantHolder, GrantedAccess};
    given.subagents.clear();
    given.granted_access = Some(GrantedAccess {
        holder: GrantHolder::Subagents,
        turn_mode: None,
        workspace_edits: false,
    });
    let changed = mirror.update("s", &given, false).unwrap().catalog.unwrap();
    assert_eq!(
        changed.permission_modes[1].description,
        "A subagent keeps its earlier access until it finishes."
    );
    given.busy = true;
    given.permission_mode = Some("yolo".into());
    given.granted_access.as_mut().unwrap().turn_mode = Some("yolo".into());
    let both = mirror.update("s", &given, false).unwrap().catalog.unwrap();
    assert_eq!(
        both.permission_modes[0].description,
        "This turn keeps YOLO. A subagent keeps its earlier access until it finishes."
    );
    given.busy = false;
    given.permission_mode = None;
    given.granted_access = None;
    let cleared = mirror.update("s", &given, false).unwrap().catalog.unwrap();
    assert_eq!(cleared.permission_modes, usual);
    given.busy = true;
    given
        .capabilities
        .permission_modes
        .push("workspaceWrite".into());
    given.next_permission_mode = Some("workspaceWrite".into());
    given.granted_access = Some(GrantedAccess {
        holder: GrantHolder::Turn,
        turn_mode: Some("readOnly".into()),
        workspace_edits: true,
    });
    assert!(
        catalog(&given, provider)
            .permission_modes
            .iter()
            .any(|mode| mode
                .description
                .contains("Files in this chat’s folder can change now."))
    );
    mirror.update("s", &held, false).unwrap();

    // What a turn that asks is asked about goes by YOLO at once.
    let mut asks = held.clone();
    asks.permission_mode = Some("readOnly".into());
    asks.next_permission_mode = Some("yolo".into());
    let catalog = catalog(&asks, provider);
    assert_eq!(catalog.permission_modes, usual);

    held.busy = false;
    held.permission_mode = held.next_permission_mode.take();
    let ended = mirror.update("s", &held, false).unwrap();
    assert_eq!(ended.state.permission_mode.as_deref(), Some("readOnly"));
    assert_eq!(ended.catalog.unwrap().permission_modes, usual);
}

#[test]
fn the_state_says_what_the_composer_can_do() {
    let mut snapshot = snapshot(Vec::new());
    let state = conversation_state(&snapshot);
    assert_eq!(state.fast_mode, None, "no fast mode to show");
    snapshot.capabilities.fast_mode = true;
    snapshot.capabilities.steer = true;
    snapshot.capabilities.send_queued_now = true;
    snapshot.busy = true;
    snapshot.permission_mode = Some("plan".into());
    let offered = |snapshot: &chat::Snapshot| {
        conversation_state(snapshot)
            .controls
            .unwrap()
            .send_queued_now
    };
    assert!(!offered(&snapshot), "nothing to send");
    snapshot.queued_messages.push(chat::QueuedMessage {
        id: "q1".into(),
        text: "Also run clippy".into(),
        editable: true,
        delivery: Default::default(),
        attachments: vec![chat::Attachment::file("/work/journal/notes.pdf")],
    });
    assert!(offered(&snapshot));
    let queued = &conversation_state(&snapshot).queued[0];
    assert_eq!(queued.text, "Also run clippy");
    assert_eq!(queued.files, ["notes.pdf"]);
    snapshot.send_now = Some(chat::SendNow::Delivering);
    let state = conversation_state(&snapshot);
    assert_eq!(
        state.fast_mode,
        Some(api::FastMode {
            state: api::FastModeState::Off,
            disabled_reason: None,
        }),
        "a provider with a fast mode it hasn't reported has it off"
    );
    let controls = state.controls.unwrap();
    assert!(controls.steer);
    assert!(!controls.send_queued_now, "not asked for twice");
    assert!(!controls.queue && !controls.remove_queued);
    assert_eq!(state.send_now, Some(api::SendNow::Delivering));
    assert_eq!(state.permission_mode.as_deref(), Some("plan"));
}

fn step_of(content: chat::ItemContent) -> api::StepTitle {
    let item = chat::Item {
        id: "step".into(),
        role: chat::Role::Assistant,
        content,
        started_at: None,
        at: None,
    };
    super::item(&item, &place()).step.expect("a step is named")
}

fn shell(command: &str, status: chat::ToolStatus) -> chat::ItemContent {
    chat::ItemContent::Command {
        label: String::new(),
        command: command.into(),
        working_directory: String::new(),
        action: chat::CommandAction::Run,
        status,
        exit_code: None,
        duration_ms: None,
        output: String::new(),
    }
}

fn tool(name: &str, input: String) -> chat::ItemContent {
    chat::ItemContent::Tool {
        name: name.into(),
        input,
        output: String::new(),
        status: chat::ToolStatus::Succeeded,
    }
}

fn titled(
    verb: &str,
    label: &str,
    path: bool,
    tally: api::StepTally,
    count: u64,
) -> api::StepTitle {
    api::StepTitle {
        verb: verb.into(),
        label: label.into(),
        path,
        tally,
        count,
    }
}

/// A shell command is named by what it did, as the desktop's row names it,
/// with paths from the conversation's directory.
#[test]
fn a_shell_step_is_named_by_what_it_did() {
    let done = chat::ToolStatus::Succeeded;
    assert_eq!(
        step_of(shell("cat src/report.rs", done)),
        titled("Read", "src/report.rs", true, api::StepTally::Read, 1)
    );
    assert_eq!(
        step_of(shell("sed -n 1,80p /home/person/project/src/lib.rs", done)),
        titled("Read", "src/lib.rs", true, api::StepTally::Read, 1)
    );
    // Several files are named by their last components and counted each.
    assert_eq!(
        step_of(shell("cat src/a.rs src/b.rs", done)),
        titled("Read", "a.rs, b.rs", false, api::StepTally::Read, 2)
    );
    // A label is bounded as the desktop bounds a summary.
    let long = format!("echo {}", "x".repeat(1000));
    let label = step_of(shell(&long, done)).label;
    assert_eq!(
        label.chars().count(),
        cagents::chat::step_title::SUMMARY_LIMIT
    );
    assert!(long.starts_with(&label));
    assert_eq!(
        step_of(shell("grep -rn foo src", done)),
        titled(
            "Searched",
            "for foo in src",
            false,
            api::StepTally::Search,
            1
        )
    );
    assert_eq!(
        step_of(shell(
            "cd crates/cli && cargo test",
            chat::ToolStatus::Running
        )),
        titled(
            "Running",
            "cargo test in crates/cli",
            false,
            api::StepTally::Run,
            1
        )
    );
    assert_eq!(
        step_of(shell("ls ~/notes", done)),
        titled("Listed", "~/notes", false, api::StepTally::List, 1)
    );
    // A command naming paths in the conversation's directory in full names
    // them from there.
    assert_eq!(
        step_of(shell("cargo fmt /home/person/project/src/a.rs", done)),
        titled("Ran", "cargo fmt src/a.rs", false, api::StepTally::Run, 1)
    );
    assert_eq!(
        step_of(shell("rm -rf target", chat::ToolStatus::Denied)),
        titled(
            "Tried to run",
            "rm -rf target",
            false,
            api::StepTally::Run,
            1
        )
    );
}

/// A tool call is titled from its whole input, though the phone is sent
/// only its start.
#[test]
fn a_tool_is_titled_from_its_whole_input() {
    let input = serde_json::json!({
        "content": "x".repeat(INPUT_HEAD_BYTES * 2),
        "file_path": "/home/person/project/src/big.rs",
    })
    .to_string();
    let content = tool("Write", input);
    let item = super::item(
        &chat::Item {
            id: "w".into(),
            role: chat::Role::Assistant,
            content,
            started_at: None,
            at: None,
        },
        &place(),
    );
    assert!(matches!(
        item.body,
        api::ItemBody::Tool { clipped: true, .. }
    ));
    let step = item.step.unwrap();
    assert!(step.path, "{step:?}");
    assert_eq!(step.label, "src/big.rs");
    assert_eq!(step.tally, api::StepTally::Tool);

    let plan = serde_json::json!({"todos": [
        {"content": "a", "status": "completed"},
        {"content": "b", "status": "in_progress"},
        {"content": "c", "status": "pending"},
    ]})
    .to_string();
    let step = step_of(tool("TodoWrite", plan));
    assert_eq!(
        format!("{} {}", step.verb, step.label),
        "Updated the plan 1 of 3 done"
    );
    assert_eq!(step.tally, api::StepTally::Tool);
    assert_eq!(
        step_of(tool("Skill", r#"{"skill":"writing-copy"}"#.into())).tally,
        api::StepTally::Skill
    );
    assert_eq!(
        step_of(tool("Hook context", String::new())).tally,
        api::StepTally::Context
    );
}

/// An edit is named by its file and counted by the files it changed; one
/// still describing itself is being prepared. Text is no step.
#[test]
fn edits_are_counted_by_their_files() {
    let change = |path: &str| chat::FileChange {
        path: path.into(),
        kind: chat::ChangeKind::Updated,
        diff: String::new(),
        lines: chat::LineOrigin::File,
        patch_too_large: false,
    };
    let edits = |changes, status| chat::ItemContent::Changes { changes, status };
    let done = chat::ToolStatus::Succeeded;
    assert_eq!(
        step_of(edits(vec![change("/home/person/project/src/a.rs")], done)),
        titled("Edited", "src/a.rs", true, api::StepTally::Edit, 1)
    );
    assert_eq!(
        step_of(edits(vec![change("a.rs"), change("b.rs")], done)),
        titled("Edited", "2 files", false, api::StepTally::Edit, 2)
    );
    // The phone counts files by path, so each is sent as the desktop keys
    // it: one named in full within the folder and relatively is one file.
    let both = edits(
        vec![
            change("/home/person/project/src/a.rs"),
            change("./src/a.rs"),
        ],
        done,
    );
    let sent = super::item(
        &chat::Item {
            content: both,
            ..text("e", "")
        },
        &place(),
    );
    let api::ItemBody::Changes { files, .. } = &sent.body else {
        panic!("{sent:?}");
    };
    assert_eq!(
        files
            .iter()
            .map(|file| file.path.as_str())
            .collect::<Vec<_>>(),
        ["src/a.rs", "src/a.rs"]
    );
    let outside = file_change(&change("/etc/hosts"), &place().directory);
    assert_eq!(outside.path, "/etc/hosts");
    // A finished edit that named no files is still one edit.
    assert_eq!(step_of(edits(Vec::new(), done)).count, 1);
    assert_eq!(
        step_of(edits(Vec::new(), chat::ToolStatus::Running)),
        titled("", "Preparing an edit", false, api::StepTally::Preparing, 1)
    );
    assert_eq!(super::item(&text("t", "hi"), &place()).step, None);
}

/// A changed file's preview is its edit card's: its first changed lines,
/// each hunk set apart and dedented by itself.
#[test]
fn a_file_change_previews_its_first_changed_lines() {
    let change = chat::FileChange {
        path: "src/lib.rs".into(),
        kind: chat::ChangeKind::Updated,
        diff: "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -10,3 +10,3 @@\n fn run() {\n-        let a = 1;\n+        let a = 2;\n }\n@@ -40 +40,2 @@\n-const RETRIES: u32 = 1;\n+const RETRIES: u32 = 3;\n+const MORE: u32 = 4;\n"
            .into(),
        lines: chat::LineOrigin::File,
        patch_too_large: false,
    };
    assert_eq!(
        file_change(&change, &place().directory).preview,
        [
            "-let a = 1;",
            "+let a = 2;",
            "",
            "-const RETRIES: u32 = 1;",
            "+const RETRIES: u32 = 3;",
        ]
    );
    // A removed line that reads like a patch header is still counted, as
    // the desktop counts the hunks.
    assert_eq!(
        (
            file_change(&change, &place().directory).added_lines,
            file_change(&change, &place().directory).removed_lines
        ),
        (3, 2)
    );
    let comment = chat::FileChange {
        diff: "--- a/q.sql\n+++ b/q.sql\n@@ -1,2 +1 @@\n--- old note\n select 1;\n".into(),
        ..change.clone()
    };
    assert_eq!(
        (
            file_change(&comment, &place().directory).added_lines,
            file_change(&comment, &place().directory).removed_lines
        ),
        (0, 1)
    );
    let json = serde_json::to_value(file_change(&change, &place().directory)).unwrap();
    assert_eq!(json["preview"][2], "");
    // A patch with no lines to show sends none.
    let empty = chat::FileChange {
        diff: String::new(),
        ..change
    };
    assert!(
        serde_json::to_value(file_change(&empty, &place().directory))
            .unwrap()
            .get("preview")
            .is_none()
    );
}

#[test]
fn a_reopened_chat_shows_only_the_time_of_its_last_exchange() {
    let mut answer = text("answer", "All clear");
    let at = 1_700_000_000_000;
    answer.at = Some(at);
    let mut saved = snapshot(vec![answer]);
    let mut mirror = Mirror::new(cagents::agent::Provider::Claude, place(), true);
    let first = mirror.update("s", &saved, true).unwrap().state;
    assert_eq!(first.finished, None);
    assert_eq!(first.last_active, Some(at));
    let json = serde_json::to_value(&first).unwrap();
    assert_eq!(json["last_active"], at);
    assert!(json.get("finished").is_none());

    let mut parked = saved.clone();
    parked.exited = true;
    parked.ready = false;
    assert_eq!(conversation_state(&parked).last_active, None);
    parked.session_id = Some("thread-1".into());
    assert_eq!(conversation_state(&parked).last_active, None);
    let mut read_only = parked.clone();
    read_only.read_only_reason = Some("Saved history".into());
    assert_eq!(conversation_state(&read_only).last_active, Some(at));
    parked.provider_parked = true;
    assert_eq!(conversation_state(&parked).last_active, Some(at));
    parked.busy = true;
    assert_eq!(conversation_state(&parked).last_active, None);

    let mut failed_mirror = Mirror::new(cagents::agent::Provider::Claude, place(), true);
    failed_mirror.resume_failure = Some(("The agent couldn't start.".into(), true));
    let mut parked_failed = saved.clone();
    parked_failed.exited = true;
    parked_failed.ready = false;
    parked_failed.provider_parked = true;
    assert_eq!(
        failed_mirror
            .update("s", &parked_failed, true)
            .unwrap()
            .state
            .last_active,
        None
    );

    for change in [
        (|s| s.busy = true) as fn(&mut chat::Snapshot),
        |s| s.waiting = true,
        |s| s.ready = false,
        |s| s.history_loading = true,
        |s| s.has_later = true,
        |s| s.error = Some("Login required".into()),
        |s| s.send_now = Some(chat::SendNow::Delivering),
        |s| s.finished_at = Some(1_700_000_100_000),
        |s| {
            s.requests.push(chat::Request {
                kind: chat::RequestKind::Question,
                id: "confirm".into(),
                title: "Keep these?".into(),
                description: String::new(),
                fields: Vec::new(),
                actions: Vec::new(),
                subject: None,
            })
        },
        |s| {
            s.queued_messages.push(chat::QueuedMessage {
                id: "next".into(),
                text: "Run the tests too".into(),
                editable: true,
                delivery: Default::default(),
                attachments: Vec::new(),
            })
        },
    ] {
        let mut changed = saved.clone();
        change(&mut changed);
        let state = conversation_state(&changed);
        assert_eq!(state.last_active, None);
        assert!(
            serde_json::to_value(state)
                .unwrap()
                .get("last_active")
                .is_none()
        );
    }

    // A state-only change must clear the old line on a connected phone.
    saved.generation += 1;
    saved.history_loading = true;
    let loading = mirror.update("s", &saved, false).unwrap();
    assert!(loading.items.is_empty());
    assert_eq!(loading.state.last_active, None);
    saved.generation += 1;
    saved.history_loading = false;
    saved.finished_at = Some(at + 1);
    let finished = mirror.update("s", &saved, false).unwrap().state;
    assert_eq!(finished.last_active, None);
    assert_eq!(finished.finished.unwrap().at, at + 1);
}

/// A settled conversation says how its last turn ended, as the desktop's
/// closing stamp does; one still at work says nothing of it.
#[test]
fn a_settled_conversation_says_how_its_last_turn_ended() {
    let ended = |detail: &str, error: Option<&str>| {
        let mut snapshot = snapshot(vec![text("a", "Done")]);
        snapshot.finished_at = Some(1_700_000_000_000);
        snapshot.detail = detail.into();
        snapshot.error = error.map(Into::into);
        snapshot
    };
    let outcome = |snapshot: &chat::Snapshot| {
        conversation_state(snapshot)
            .finished
            .map(|finished| (finished.outcome, finished.at))
    };
    let at = 1_700_000_000_000;
    assert_eq!(
        outcome(&ended("", None)),
        Some((api::TurnOutcome::Finished, at))
    );
    assert_eq!(
        outcome(&ended(chat::TURN_INTERRUPTED, None)),
        Some((api::TurnOutcome::Stopped, at))
    );
    assert_eq!(
        outcome(&ended(chat::TURN_OUTCOME_UNKNOWN, None)),
        Some((api::TurnOutcome::Unknown, at))
    );
    assert_eq!(
        outcome(&ended("Turn failed", None)),
        Some((api::TurnOutcome::Failed, at))
    );
    assert_eq!(
        outcome(&ended("", Some("Usage limit reached"))),
        Some((api::TurnOutcome::FinishedWithError, at))
    );
    let mut working = ended("", None);
    working.busy = true;
    assert_eq!(outcome(&working), None);
    let mut unstamped = ended("", None);
    unstamped.finished_at = None;
    assert_eq!(outcome(&unstamped), None);
    let json = serde_json::to_value(conversation_state(&ended("", None))).unwrap();
    assert_eq!(
        json["finished"],
        serde_json::json!({"outcome": "finished", "at": at})
    );

    // The outcome is kept from when the turn ended: only the provider's own
    // later account of it moves an ordinary finish.
    let mut mirror = Mirror::new(cagents::agent::Provider::Claude, place(), true);
    let first = mirror.update("s", &ended("", None), true).unwrap();
    assert_eq!(
        first.state.finished.map(|finished| finished.outcome),
        Some(api::TurnOutcome::Finished)
    );
    let later = mirror
        .update("s", &ended(chat::TURN_INTERRUPTED, None), false)
        .unwrap();
    assert_eq!(
        later.state.finished.map(|finished| finished.outcome),
        Some(api::TurnOutcome::Stopped)
    );
    // A reset always sends the state, so what it holds is asserted.
    let notice = mirror
        .update("s", &ended("Turn failed", None), true)
        .unwrap();
    assert_eq!(
        notice.state.finished.map(|finished| finished.outcome),
        Some(api::TurnOutcome::Stopped)
    );
}

/// An item the daemon did not change between publications is not
/// translated again, and a reset still sends it.
#[test]
fn an_unchanged_item_is_sent_again_only_on_a_reset() {
    let mut mirror = Mirror::new(cagents::agent::Provider::Claude, place(), true);
    let first = snapshot(vec![command("c", "out")]);
    mirror.update("s", &first, true).unwrap();
    let mut next = first.clone();
    next.generation += 1;
    next.items.push(Arc::new(text("t", "Done")));
    let update = mirror.update("s", &next, false).unwrap();
    assert_eq!(
        update
            .items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        ["t"]
    );
    // Mark the held translation: an unchanged item sends it as held, and
    // one the daemon replaced, even with the same content, is translated
    // again.
    mirror.items.get_mut("c").unwrap().1.step = None;
    let reset = mirror.update("s", &next, true).unwrap();
    assert_eq!(reset.items.len(), 2);
    assert_eq!(reset.items[0].step, None);
    let mut replaced = next.clone();
    replaced.items[0] = Arc::new((*next.items[0]).clone());
    let reset = mirror.update("s", &replaced, true).unwrap();
    assert!(reset.items[0].step.is_some());
}

#[test]
fn an_answers_picture_is_looked_at_again_when_the_phone_follows_it_anew() {
    let folder = tempfile::tempdir().unwrap();
    let shot = folder.path().join("shot.gif");
    std::fs::write(&shot, b"GIF89a\x04\x00\x03\x00").unwrap();
    let mut mirror = Mirror::new(
        Provider::Claude,
        Place {
            directory: folder.path().into(),
            home: None,
        },
        true,
    );
    let shows = snapshot(vec![text("answer", "Done. ![After](shot.gif)")]);
    let first = mirror.update("session", &shows, true).unwrap();
    let [picture] = &first.items[0].pictures[..] else {
        panic!("one picture")
    };
    assert_eq!((picture.width, picture.height), (4, 3));
    assert_eq!(picture.address, "shot.gif");

    std::fs::remove_file(&shot).unwrap();
    // Not with every word of the turn after it.
    assert!(mirror.update("session", &shows, false).is_none());
    let again = mirror.update("session", &shows, true).unwrap();
    assert!(again.items[0].pictures[0].unavailable.is_some());
}

#[test]
fn a_picture_arriving_in_text_is_sent_with_its_item_rather_than_as_an_append() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("shot.gif"), b"GIF89a\x04\x00\x03\x00").unwrap();
    let mut mirror = Mirror::new(
        Provider::Claude,
        Place {
            directory: folder.path().into(),
            home: None,
        },
        true,
    );
    let mut update = |body: &str| {
        mirror
            .update("session", &snapshot(vec![text("answer", body)]), false)
            .unwrap()
    };
    update("Done. ![Aft");
    let whole = update("Done. ![After](shot.gif)");
    assert!(whole.appends.is_empty());
    assert_eq!(whole.items[0].pictures.len(), 1);
    let more = update("Done. ![After](shot.gif) Say");
    assert!(more.items.is_empty());
    assert_eq!(more.appends.len(), 1);
}

#[test]
fn an_image_a_tool_returned_can_be_read() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("shot.gif"), b"GIF89a\x04\x00\x03\x00").unwrap();
    let mut mirror = Mirror::new(
        Provider::Claude,
        Place {
            directory: folder.path().into(),
            home: None,
        },
        true,
    );
    let mut image = text("image", "");
    image.content = chat::ItemContent::Image {
        path: "shot.gif".into(),
        description: "A screenshot".into(),
        reference: None,
        steered: false,
    };
    let update = mirror
        .update("session", &snapshot(vec![image]), true)
        .unwrap();
    assert!(matches!(
        update.items[0].body,
        api::ItemBody::Image {
            available: true,
            ..
        }
    ));
    assert_eq!(update.items[0].pictures[0].height, 3);
}

#[test]
fn a_phone_shown_no_files_still_reads_the_images_the_computer_stored() {
    let mut mirror = Mirror::new(Provider::Claude, place(), false);
    let mut image = text("image", "");
    image.role = chat::Role::User;
    let mut told = |reference| {
        image.content = chat::ItemContent::Image {
            path: "shot.gif".into(),
            description: "A photo".into(),
            reference,
            steered: false,
        };
        let update = mirror
            .update("session", &snapshot(vec![image.clone()]), true)
            .unwrap();
        let api::ItemBody::Image { available, .. } = update.items[0].body else {
            panic!("an image")
        };
        (available, update.items[0].pictures.len())
    };
    let stored = chat::ImageReference {
        id: uuid::Uuid::nil(),
        number: 1,
        device: uuid::Uuid::nil(),
        name: "shot".into(),
        sha256: String::new(),
        extension: "gif".into(),
    };
    assert_eq!(told(Some(stored)), (true, 0));
    assert_eq!(told(None), (false, 0));
}

#[test]
fn text_still_arriving_keeps_what_was_told_of_its_pictures() {
    let folder = tempfile::tempdir().unwrap();
    let shot = folder.path().join("shot.gif");
    std::fs::write(&shot, b"GIF89a\x04\x00\x03\x00").unwrap();
    let mut mirror = Mirror::new(
        Provider::Claude,
        Place {
            directory: folder.path().into(),
            home: None,
        },
        true,
    );
    let shows = |body: &str| snapshot(vec![text("answer", body)]);
    mirror
        .update("session", &shows("![After](shot.gif)"), true)
        .unwrap();
    std::fs::remove_file(&shot).unwrap();
    let more = mirror
        .update("session", &shows("![After](shot.gif) Say"), false)
        .unwrap();
    assert!(more.items.is_empty());
    assert_eq!(more.appends.len(), 1);
    // One named since is looked for.
    let another = mirror
        .update(
            "session",
            &shows("![After](shot.gif) Say ![B](b.gif)"),
            false,
        )
        .unwrap();
    let pictures = &another.items[0].pictures;
    assert!(pictures[0].unavailable.is_none());
    assert!(pictures[1].unavailable.is_some());
}

/// What `activity` alone would hide: each row as the desktop says it, and
/// `activity` as it was for a phone from before.
#[test]
fn a_phone_is_told_what_an_agent_is_really_doing() {
    use cagents::agent::standing::{Failure, Standing};
    let id = TerminalId::new();
    let member = |state, standing, failure: Option<&str>| directory::Member {
        session: directory::Entry {
            id,
            surface: directory::Surface::Chat,
            provider: Some(Provider::Claude),
            title: None,
            channel: None,
            view_scope: None,
            channel_repository: None,
            lineage_channel: None,
            state,
            directory: None,
            worktree: None,
            project: None,
            project_name: None,
            delegation: None,
            relation: directory::Relation::Peer,
            lineage: Lineage(id),
        },
        exited: false,
        failure: failure.map(Into::into),
        active_at: None,
        limit: None,
        account: None,
        cache: None,
        context: None,
        request: None,
        background: None,
        standing,
    };
    let told = |member: &directory::Member| {
        let session = session(member, None, None, &mut unnamed);
        (session.activity, session.standing, session.failure)
    };
    use ActivityState as Does;
    let refused = Some("Usage limit reached");
    for (state, standing, failure, activity, word) in [
        // Its subagents work on.
        (
            Does::Working,
            Standing::Limited,
            refused,
            api::Activity::Working,
            api::Standing::Limited,
        ),
        (
            Does::Working,
            Standing::Stopping,
            None,
            api::Activity::Working,
            api::Standing::Stopping,
        ),
        (
            Does::Idle,
            Standing::Starting,
            None,
            api::Activity::Idle,
            api::Standing::Starting,
        ),
        (
            Does::Idle,
            Standing::Failed(Failure::Failed),
            Some("Exited with 1"),
            api::Activity::Idle,
            api::Standing::Failed,
        ),
        (
            Does::Idle,
            Standing::Failed(Failure::Crashed),
            None,
            api::Activity::Idle,
            api::Standing::Crashed,
        ),
        (
            Does::Idle,
            Standing::Failed(Failure::CutOff),
            None,
            api::Activity::Idle,
            api::Standing::CutOff,
        ),
        (
            Does::Unknown,
            Standing::NotConnected,
            None,
            api::Activity::Unknown,
            api::Standing::NotConnected,
        ),
        (
            Does::Background,
            Standing::Background,
            None,
            api::Activity::Working,
            api::Standing::Background,
        ),
        (
            Does::LeftRunning,
            Standing::Background,
            None,
            api::Activity::Idle,
            api::Standing::LeftRunning,
        ),
        (
            Does::Scheduled,
            Standing::Idle,
            None,
            api::Activity::Idle,
            api::Standing::Scheduled,
        ),
    ] {
        assert_eq!(
            told(&member(state, Some(standing), failure)),
            (activity, Some(word), failure.map(Into::into)),
            "{standing:?}"
        );
    }

    // What `activity` says is all there is to say, and a daemon that can't
    // tell changes nothing.
    for state in [Does::Working, Does::Idle, Does::Unknown] {
        assert_eq!(told(&member(state, None, None)).1, None);
    }
    assert_eq!(
        told(&member(Does::Idle, None, refused)),
        (api::Activity::Idle, None, refused.map(Into::into))
    );
    // The person comes first, and an exit is said by itself.
    let asks = member(Does::Approval, Some(Standing::Limited), refused);
    assert_eq!(told(&asks).1, None);
    let mut gone = member(Does::Idle, Some(Standing::NotRunning), refused);
    gone.exited = true;
    assert_eq!(told(&gone).1, None);
    gone.standing = Some(Standing::Failed(Failure::Crashed));
    assert_eq!(told(&gone).1, None);
    // Its provider knows nothing of what it asked to save, at work or not.
    let asked = Some("Save the command “Release notes”");
    for (state, activity) in [
        (Does::Idle, api::Activity::Idle),
        (Does::Working, api::Activity::Working),
    ] {
        let asks = member(state, Some(Standing::Approval), None);
        let waits = session(&asks, asked, None, &mut unnamed);
        assert_eq!(waits.activity, api::Activity::Waiting);
        assert_eq!(waits.waiting_for, Some(api::WaitingFor::Approval));
        assert_eq!((waits.standing, waits.request), (None, None));
        assert_eq!(
            waits.saved_request.as_deref(),
            Some("Decide on your computer: Save the command “Release notes”")
        );
        // Its provider asked since the sessions were read, which the next
        // read says with what it asks.
        let since = session(&asks, None, None, &mut unnamed);
        assert_eq!((since.activity, since.waiting_for), (activity, None));
        // Decided, it goes at once.
        let decided = member(state, Some(Standing::Idle), None);
        assert_eq!(
            session(&decided, asked, None, &mut unnamed).saved_request,
            None
        );
    }
    // What its provider asks comes first.
    let question = member(Does::Question, Some(Standing::Approval), None);
    let question = session(&question, asked, None, &mut unnamed);
    assert_eq!(question.waiting_for, Some(api::WaitingFor::Question));
    assert_eq!(question.saved_request, None);
    // An auto-resuming usage wait marks the session's limit as going on by
    // itself, even without a provider-reported UsageLimit; stopped or overdue
    // waits do not.
    let wait_view = |chat, state, until_ms| LimitWaitView {
        chat,
        state,
        until_ms,
        back: false,
        own: false,
        account: None,
    };
    let mut limited = member(Does::Idle, Some(Standing::Limited), refused);
    let waiting = wait_view(
        limited.session.id,
        LimitWaitState::Waiting,
        Some(1_700_009_000_000),
    );
    assert_eq!(
        session(&limited, None, Some(&waiting), &mut unnamed).limit,
        Some(api::SessionLimit {
            resets_at: Some(1_700_009_000_000),
            reset: None,
            goes_on: true,
        })
    );
    limited.limit = Some(directory::UsageLimit {
        summary: "Claude weekly limit reached".into(),
        reset: Some("Monday".into()),
        resets_at: None,
    });
    assert_eq!(
        session(&limited, None, Some(&waiting), &mut unnamed).limit,
        Some(api::SessionLimit {
            resets_at: Some(1_700_009_000_000),
            reset: Some("Monday".into()),
            goes_on: true,
        })
    );
    for state in [
        LimitWaitState::Ended,
        LimitWaitState::Overdue,
        LimitWaitState::Unsure,
    ] {
        let stopped = wait_view(limited.session.id, state, Some(1_700_009_000_000));
        assert_eq!(
            session(&limited, None, Some(&stopped), &mut unnamed)
                .limit
                .map(|limit| limit.goes_on),
            Some(false),
            "{state:?}"
        );
    }
    // The person settled this failure on the computer.
    let settled = member(Does::Idle, Some(Standing::Idle), Some("Exited with 1"));
    assert_eq!(told(&settled), (api::Activity::Idle, None, None));
    // Nobody could have settled an automation's.
    let mut automated = settled;
    automated.session.delegation = Some(directory::Delegation {
        agent: AgentId::new(),
        owner: directory::Owner::Automation(uuid::Uuid::new_v4()),
        run: None,
        run_state: None,
    });
    assert_eq!(told(&automated).2, Some("Exited with 1".into()));
    // Why the daemon lost its connection says nothing of the agent.
    let lost = member(
        Does::Unknown,
        Some(Standing::NotConnected),
        Some("Broken pipe"),
    );
    assert_eq!(
        told(&lost),
        (
            api::Activity::Unknown,
            Some(api::Standing::NotConnected),
            None
        )
    );
}

#[test]
fn a_conversation_says_that_it_starts_or_stops() {
    let mut snapshot = chat::Snapshot::default();
    let standing = |snapshot: &chat::Snapshot| conversation_state(snapshot).standing;
    assert_eq!(standing(&snapshot), Some(api::Standing::Starting));
    snapshot.error = Some("Claude could not start".into());
    assert_eq!(standing(&snapshot), None);
    snapshot.error = None;
    snapshot.ready = true;
    assert_eq!(standing(&snapshot), None);
    snapshot.busy = true;
    snapshot.detail = chat::TURN_STOPPING.into();
    assert_eq!(standing(&snapshot), Some(api::Standing::Stopping));
}

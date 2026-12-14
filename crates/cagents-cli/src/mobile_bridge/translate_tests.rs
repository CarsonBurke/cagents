use std::{path::PathBuf, sync::Arc};

use super::*;
use cagents::{
    agent_execution::{Lineage, Origin},
    model::{AgentId, ChannelId, TerminalId},
    workspace_model::{ModelChannel, ModelProject, NavigationOrder},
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
fn a_watch_starts_with_everything_and_then_streams_text_as_appends() {
    let mut mirror = Mirror::new(cagents::agent::Provider::Claude);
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
fn nothing_is_sent_when_nothing_the_phone_shows_changed() {
    let mut mirror = Mirror::new(cagents::agent::Provider::Claude);
    let held = snapshot(vec![text("a", "Hello")]);
    mirror.update("s", &held, true).unwrap();
    let mut republished = held.clone();
    republished.generation = 2;
    assert_eq!(mirror.update("s", &republished, false), None);
}

#[test]
fn a_turn_that_ends_after_its_last_text_is_sent_as_idle() {
    let mut mirror = Mirror::new(cagents::agent::Provider::Claude);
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
    let mut mirror = Mirror::new(cagents::agent::Provider::Claude);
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
    } = item(&command("b", &output)).body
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
    };
    assert_eq!(
        file_change(&change),
        api::FileChange {
            path: "src/new.rs".into(),
            change: api::ChangeKind::Renamed,
            from: Some("src/old.rs".into()),
            added_lines: 2,
            removed_lines: 1,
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

#[test]
fn delegated_sessions_show_their_owners_and_own_task_titles() {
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
        limit: None,
        account: None,
        cache: None,
        context: None,
        request: None,
    };
    let translated = session(&member, &HashMap::new(), &mut unnamed);
    assert_eq!(translated.id, id.to_string());
    assert_eq!(translated.provider.as_deref(), Some("codex"));
    assert_eq!(translated.activity, api::Activity::Working);
    assert!(translated.watchable);
    assert_eq!(
        translated.agent,
        Some(api::Agent {
            id: agent.to_string(),
            owner: api::AgentOwner::Session,
            owner_lineage: Some(owner.to_string()),
            run: Some(api::RunState::Running),
        })
    );

    // The phone sees the agent's own accepted task even when the directory
    // title was inherited from its parent or supplied by a provider.
    let mut other = member.clone();
    let other_agent = AgentId::new();
    other.session.delegation.as_mut().unwrap().agent = other_agent;
    let mut parent = member.clone();
    parent.session.delegation = None;
    let labels = HashMap::from([
        (agent, "rust · check the host lane".into()),
        (other_agent, "android · review the fake bridge".into()),
    ]);
    assert_eq!(
        session(&member, &labels, &mut unnamed).title.as_deref(),
        Some("rust · check the host lane")
    );
    assert_eq!(
        session(&other, &labels, &mut unnamed).title.as_deref(),
        Some("android · review the fake bridge")
    );
    assert_eq!(
        session(&parent, &labels, &mut unnamed).title.as_deref(),
        Some("Fix the build")
    );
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
    };
    let translated = session(&member, &HashMap::new(), &mut by_directory);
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
    let translated = session(&member, &HashMap::new(), &mut unnamed);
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
    });
    assert_eq!(
        session(&member, &HashMap::new(), &mut unnamed).request,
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
    });
    assert_eq!(
        session(&member, &HashMap::new(), &mut unnamed)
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
    assert_eq!(
        session(&member, &HashMap::new(), &mut unnamed).request,
        None
    );
    member.session.state = ActivityState::Plan;
    member.exited = true;
    assert_eq!(
        session(&member, &HashMap::new(), &mut unnamed).request,
        None
    );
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
        item(&long_input).body,
        api::ItemBody::Tool {
            clipped: true,
            output_clipped: false,
            ..
        }
    ));
    let long_output = make_tool("args".into(), "output".repeat(OUTPUT_TAIL_BYTES));
    assert!(matches!(
        item(&long_output).body,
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
fn the_catalog_is_sent_with_a_reset_and_again_only_when_it_changes() {
    let mut mirror = Mirror::new(cagents::agent::Provider::Claude);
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
        attachments: Vec::new(),
    });
    assert!(offered(&snapshot));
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

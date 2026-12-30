use super::tests::card_view;
use super::*;
use crate::app::chat_ui::test_support::{
    a11y_nodes, centre, laid_out, mount_focused, operated, said,
};
use crate::app::chat_ui::tests::chat_runtime;
use crate::chat::{Role, ToolStatus};
use iced::advanced::{
    Layout, layout,
    widget::{self, Operation, Tree},
};

fn provider_error(id: &str, provider: Provider, text: &str) -> chat::Item {
    let mut error = said(id, Role::System, text);
    assert!(chat::failure::mark_provider_error(provider, &mut error));
    error
}

fn child(id: &str, status: ToolStatus, waiting: bool) -> chat::Subagent {
    chat::Subagent {
        id: id.into(),
        kind: "reviewer".into(),
        description: format!("{id} — implementation detail with a very long descriptive name ")
            .repeat(8),
        model: None,
        status,
        waiting,
        detail: String::new(),
        background: true,
        items: Vec::new(),
    }
}

/// The daemon's judgment that a usage limit stops the conversation, which
/// its tab and its own status both follow.
fn judged_limit() -> Option<crate::agent_execution::directory::UsageLimit> {
    Some(crate::agent_execution::directory::UsageLimit {
        summary: "Claude limit reached".into(),
        reset: None,
        resets_at: None,
    })
}

fn quota(reset: &str, request: &str) -> String {
    format!(
        "You've hit your limit · resets {reset} (America/Los_Angeles)\nAPI Error: 429\nrequest-id: {request}\nmodel: disposable-fixture"
    )
}

#[test]
fn equivalent_provider_failures_and_replay_have_one_projection_and_keep_original_sources() {
    let a = quota("1:30pm", "first");
    let b = quota("1:30pm", "second");
    let (mut runtime, handle) = frame_cost::live_runtime(&[
        said("prompt", Role::User, "Review this change"),
        provider_error("a", Provider::Claude, &a),
        provider_error("b", Provider::Claude, &b),
    ]);
    let mut snapshot = runtime.snapshot.as_ref().clone();
    snapshot.generation += 1;
    snapshot.error = Some(format!("Claude: rate_limit\n{b}"));
    handle.publish_snapshot_for_test(snapshot.clone());
    runtime.refresh();
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    let key = runtime.failure_ui.incidents[0].key.clone();
    let full = runtime.failure_details(&key).unwrap();
    assert!(full.contains(&a));
    assert!(full.contains(&b));
    assert_eq!(
        runtime.snapshot.items.len(),
        3,
        "projection must not delete provider history"
    );
    let before = runtime.failure_ui.revision;
    snapshot.generation += 1;
    handle.publish_snapshot_for_test(snapshot);
    runtime.refresh();
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    assert_eq!(runtime.failure_ui.revision, before);
}

#[test]
fn different_resets_and_separate_user_exchanges_keep_distinct_history() {
    let early = quota("1:30pm", "early");
    let later = quota("2:30pm", "later");
    let (runtime, _) = frame_cost::live_runtime(&[
        said("p1", Role::User, "First request"),
        provider_error("e1", Provider::Claude, &early),
        provider_error("e2", Provider::Claude, &later),
        said("p2", Role::User, "A later request"),
        provider_error("e3", Provider::Claude, &early),
    ]);
    assert_eq!(runtime.failure_ui.incidents.len(), 3);
    let keys: HashSet<_> = runtime
        .failure_ui
        .incidents
        .iter()
        .map(|incident| &incident.key)
        .collect();
    assert_eq!(keys.len(), 3);
}

#[test]
fn tool_service_errors_and_quoted_provider_errors_do_not_become_account_failures() {
    let mut service = said("service", Role::Assistant, "");
    service.content = ItemContent::Tool {
        name: "Bash".into(),
        input: "run-service".into(),
        output: "service quota exceeded; authentication failed".into(),
        status: ToolStatus::Failed,
    };
    let quoted = quota("1:30pm", "quoted");
    let (runtime, _) = frame_cost::live_runtime(&[
        service,
        said("user", Role::User, &quoted),
        said("answer", Role::Assistant, &quoted),
        said("system-quotation", Role::System, &quoted),
    ]);
    assert!(runtime.failure_ui.incidents.is_empty());
    assert!(!runtime.cache["service"].diagnostic);
    assert!(!runtime.cache["user"].diagnostic);
    assert!(!runtime.cache["answer"].diagnostic);
    assert!(!runtime.cache["system-quotation"].diagnostic);
}

#[test]
fn failed_child_detail_without_items_is_complete_copyable_and_separate_from_other_children() {
    let (mut runtime, handle) = frame_cost::live_runtime(&[]);
    let mut failed = child("failed", ToolStatus::Failed, false);
    failed.detail = format!(
        "Connection reset by peer\n{}\nrequest-id: child-A",
        "diagnostic ".repeat(300)
    );
    let mut other = child("other", ToolStatus::Failed, false);
    other.detail = "request-id: child-B\nA different tool was refused".into();
    let mut snapshot = runtime.snapshot.as_ref().clone();
    snapshot.generation += 1;
    snapshot.subagents = vec![failed.clone(), other.clone()];
    handle.publish_snapshot_for_test(snapshot);
    runtime.refresh();
    assert_eq!(runtime.failure_ui.incidents.len(), 2);
    for expected in [&failed, &other] {
        let incident = runtime
            .failure_ui
            .incidents
            .iter()
            .find(|incident| incident.child_scope.as_deref() == Some(expected.id.as_str()))
            .unwrap();
        assert_eq!(
            runtime.failure_details(&incident.key).unwrap(),
            expected.detail
        );
    }
    assert!(
        runtime.error.is_none(),
        "a child's detail is not a parent failure"
    );
}

#[test]
fn stable_child_error_sources_keep_distinct_incidents_and_exact_replay_is_idempotent() {
    let (mut runtime, handle) = frame_cost::live_runtime(&[]);
    let first_id = "11111111-1111-4111-8111-111111111111:0";
    let second_id = "22222222-2222-4222-8222-222222222222:0";
    let first_raw = quota("1:30pm", "first-child-request");
    let second_raw = quota("1:30pm", "second-child-request");
    let mut agent = child("worker", ToolStatus::Failed, false);
    agent.items = vec![
        Arc::new(provider_error(first_id, Provider::Claude, &first_raw)),
        Arc::new(provider_error(second_id, Provider::Claude, &second_raw)),
    ];
    let mut snapshot = runtime.snapshot.as_ref().clone();
    snapshot.generation += 1;
    snapshot.subagents = vec![agent];
    handle.publish_snapshot_for_test(snapshot.clone());
    runtime.refresh();
    assert_eq!(runtime.failure_ui.incidents.len(), 2);
    let mut keys = Vec::new();
    for (id, expected) in [(first_id, &first_raw), (second_id, &second_raw)] {
        let (incident, first) = runtime.failure_ui.child_item("worker", id).unwrap();
        assert!(
            first,
            "each distinct stable source owns its visible diagnostic"
        );
        assert_eq!(
            runtime.failure_details(&incident.key).as_deref(),
            Some(expected.as_str())
        );
        keys.push(incident.key.clone());
    }
    assert_ne!(keys[0], keys[1]);
    let revision = runtime.failure_ui.revision;
    snapshot.generation += 1;
    handle.publish_snapshot_for_test(snapshot);
    runtime.refresh();
    assert_eq!(runtime.failure_ui.incidents.len(), 2);
    assert_eq!(runtime.failure_ui.revision, revision);
    assert_eq!(runtime.snapshot.subagents[0].items.len(), 2);
    for (id, key) in [(first_id, &keys[0]), (second_id, &keys[1])] {
        assert_eq!(
            &runtime.failure_ui.child_item("worker", id).unwrap().0.key,
            key
        );
    }
}

#[test]
fn one_proven_claude_error_carrier_groups_raw_blocks_but_preserves_distinct_causes() {
    for selected_child in [false, true] {
        for unknown_first in [false, true] {
            let (mut runtime, handle) = frame_cost::live_runtime(&[]);
            let cause = quota("1:30pm", "multi-block-cause");
            let raw = "HTTP 429\nRequest body: {\"model\":\"disposable-fixture\",\"input\":\"original request\"}\nrequest-id: unclassified-raw-block";
            let carrier = "33333333-3333-4333-8333-333333333333";
            let cause_id = format!("{carrier}:{}", usize::from(unknown_first));
            let raw_id = format!("{carrier}:{}", usize::from(!unknown_first));
            let cause_item = Arc::new(provider_error(&cause_id, Provider::Claude, &cause));
            let raw_item = Arc::new(provider_error(&raw_id, Provider::Claude, raw));
            let (items, expected_copy) = if unknown_first {
                (
                    vec![raw_item.clone(), cause_item.clone()],
                    format!("{raw}\n\n---\n\n{cause}"),
                )
            } else {
                (
                    vec![cause_item.clone(), raw_item.clone()],
                    format!("{cause}\n\n---\n\n{raw}"),
                )
            };
            let first_id = items[0].id.clone();
            let mut snapshot = runtime.snapshot.as_ref().clone();
            snapshot.generation += 1;
            if selected_child {
                let mut agent = child("carrier-child", ToolStatus::Failed, false);
                agent.items = items;
                snapshot.subagents = vec![agent];
                runtime.selected_subagent = Some("carrier-child".into());
            } else {
                snapshot.items = items;
            }
            handle.publish_snapshot_for_test(snapshot.clone());
            runtime.refresh();
            assert_eq!(
                runtime.failure_ui.incidents.len(),
                1,
                "child={selected_child}, raw first={unknown_first}"
            );
            let incident = &runtime.failure_ui.incidents[0];
            assert_eq!(
                incident.kind,
                Some(chat::failure::FailureKind::AccountLimit)
            );
            assert!(incident.summary.contains("1:30pm"));
            let key = incident.key.clone();
            for id in [&cause_id, &raw_id] {
                if selected_child {
                    let (found, first) =
                        runtime.failure_ui.child_item("carrier-child", id).unwrap();
                    assert_eq!(found.key, key);
                    assert_eq!(first, id == &first_id);
                } else {
                    let found = runtime.failure_ui.item(id).unwrap();
                    assert_eq!(found.key, key);
                    assert_eq!(found.first_item.as_deref(), Some(first_id.as_str()));
                }
            }
            assert_eq!(
                runtime.failure_details(&key).as_deref(),
                Some(expected_copy.as_str())
            );
            assert_eq!(
                chat::failure::provider_error_text(Provider::Claude, &cause_item),
                Some(cause.as_str())
            );
            assert_eq!(
                chat::failure::provider_error_text(Provider::Claude, &raw_item),
                Some(raw)
            );
            let revision = runtime.failure_ui.revision;
            snapshot.generation += 1;
            handle.publish_snapshot_for_test(snapshot.clone());
            runtime.refresh();
            assert_eq!(runtime.failure_ui.incidents.len(), 1);
            assert_eq!(runtime.failure_ui.revision, revision);
            assert_eq!(
                runtime.failure_details(&key).as_deref(),
                Some(expected_copy.as_str())
            );

            let distinct =
                "Connection reset by peer\nrequest-id: distinct-classified-cause-in-same-carrier";
            let distinct_id = format!("{carrier}:2");
            let distinct_item = Arc::new(provider_error(&distinct_id, Provider::Claude, distinct));
            if selected_child {
                snapshot.subagents[0].items.push(distinct_item);
            } else {
                snapshot.items.push(distinct_item);
            }
            snapshot.generation += 1;
            handle.publish_snapshot_for_test(snapshot);
            runtime.refresh();
            assert_eq!(
                runtime.failure_ui.incidents.len(),
                2,
                "a different classified cause cannot disappear into the quota incident"
            );
            let other = runtime
                .failure_ui
                .incidents
                .iter()
                .find(|incident| incident.kind == Some(chat::failure::FailureKind::Connection))
                .unwrap();
            assert_ne!(other.key, key);
            assert_eq!(
                runtime.failure_details(&other.key).as_deref(),
                Some(distinct)
            );
            assert_eq!(
                runtime.failure_details(&key).as_deref(),
                Some(expected_copy.as_str())
            );
        }
    }
}

#[test]
fn large_diagnostic_preview_and_find_are_bounded_while_full_copy_keeps_exact_source() {
    let needle = "ISSUE1506_SUFFIX_needle_λ";
    let raw = format!(
        "{}\n{}\n{needle}\n",
        quota("1:30pm", "full-copy"),
        "technical-body ".repeat(160_000)
    );
    assert!(raw.len() >= 2 * 1024 * 1024);
    let (mut runtime, handle) =
        frame_cost::live_runtime(&[provider_error("error", Provider::Claude, &raw)]);
    let cached = &runtime.cache["error"];
    assert!(cached.diagnostic);
    assert!(cached.markdown.items().is_empty());
    assert!(cached.fences.is_empty());
    let revision = cached.revision;
    let original = runtime.snapshot.items[0].clone();
    let mut snapshot = runtime.snapshot.as_ref().clone();
    snapshot.generation += 1;
    snapshot.detail = "Unrelated status update".into();
    handle.publish_snapshot_for_test(snapshot);
    runtime.refresh();
    assert!(Arc::ptr_eq(&original, &runtime.snapshot.items[0]));
    assert_eq!(runtime.cache["error"].revision, revision);
    let key = runtime.failure_ui.incidents[0].key.clone();
    assert_eq!(runtime.failure_details(&key).as_deref(), Some(raw.as_str()));
    assert_eq!(
        chat::failure::provider_error_text(Provider::Claude, &runtime.snapshot.items[0]),
        Some(raw.as_str())
    );
    assert_eq!(
        runtime
            .item_copy_text(CopyPart::Text, &runtime.snapshot.items[0].content)
            .unwrap(),
        format!("Provider request failed\n\n{raw}")
    );
    assert!(
        runtime.failure_preview(&key).is_none(),
        "collapsed diagnostics have no prepared preview"
    );
    runtime.cache_failure_preview(&key);
    let (preview, omitted) = runtime.failure_preview(&key).unwrap();
    assert!(preview.len() <= 8192 && omitted);
    assert!(raw.starts_with(preview));
    assert!(!preview.contains(needle));
    runtime.find = Some(needle.into());
    assert_eq!(
        runtime.reveal_failure_for_find("error").as_deref(),
        Some("error")
    );
    let (preview, omitted) = runtime.failure_preview(&key).unwrap();
    assert!(preview.len() <= 8192 && omitted);
    assert!(
        preview.contains(needle),
        "Find must reveal the actual suffix in its bounded preview"
    );
    assert!(runtime.failure_ui.expanded.contains(&key));
    assert!(runtime.failure_ui.find_expanded.contains(&key));
    assert_eq!(runtime.failure_details(&key).as_deref(), Some(raw.as_str()));
    runtime.restore_failure_find();
    assert!(!runtime.failure_ui.expanded.contains(&key));
    assert!(runtime.failure_preview(&key).is_none());
}

#[test]
fn manually_expanded_details_survive_find_query_changes_and_close_without_new_publication() {
    let needle = "ISSUE1506_MANUAL_DETAILS_SUFFIX_λ";
    let raw = format!(
        "{}\n{}\n{needle}\n",
        quota("1:30pm", "manual-open"),
        "prefix ".repeat(10_000)
    );
    let (mut runtime, _) =
        frame_cost::live_runtime(&[provider_error("manual-error", Provider::Claude, &raw)]);
    let generation = runtime.snapshot.generation;
    let original = runtime.snapshot.items[0].clone();
    let key = runtime.failure_ui.incidents[0].key.clone();
    runtime.failure_ui.expanded.edit().insert(key.clone());
    runtime.cache_failure_preview(&key);
    assert!(raw.starts_with(runtime.failure_preview(&key).unwrap().0));

    // The same Runtime calls made by Find: restore the previous disclosure,
    // change the query and refresh, then reveal the matched diagnostic.
    runtime.restore_find_disclosures();
    runtime.find = Some(needle.into());
    runtime.refresh_find();
    assert_eq!(
        runtime.reveal_failure_for_find("manual-error").as_deref(),
        Some("manual-error")
    );
    let (preview, omitted) = runtime.failure_preview(&key).unwrap();
    assert!(preview.len() <= 8192 && omitted && preview.contains(needle));
    assert!(
        !runtime.failure_ui.find_expanded.contains(&key),
        "Find must preserve the reader's already open panel"
    );

    runtime.restore_find_disclosures();
    runtime.find = Some("UNRELATED_QUERY_NOT_PRESENT_IN_THE_DIAGNOSTIC".into());
    runtime.refresh_find();
    assert!(runtime.find_matches.is_empty());
    assert!(runtime.failure_ui.expanded.contains(&key));
    let (preview, omitted) = runtime.failure_preview(&key).unwrap();
    assert!(preview.len() <= 8192 && omitted);
    assert!(raw.starts_with(preview));
    assert!(
        !preview.contains(needle),
        "an unrelated Find must not keep the old suffix window"
    );

    // CloseFind restores temporary disclosure, clears Find and refreshes the
    // remaining manually expanded preview without waiting for provider data.
    runtime.restore_find_disclosures();
    runtime.find = None;
    runtime.refresh_failure_previews();
    assert!(runtime.failure_ui.expanded.contains(&key));
    let (preview, omitted) = runtime.failure_preview(&key).unwrap();
    assert!(!preview.is_empty() && preview.len() <= 8192 && omitted);
    assert!(raw.starts_with(preview));
    assert_eq!(runtime.failure_details(&key).as_deref(), Some(raw.as_str()));
    assert_eq!(runtime.snapshot.generation, generation);
    assert!(Arc::ptr_eq(&original, &runtime.snapshot.items[0]));
}

/// While a subagent's transcript is open, a usage limit on the main
/// conversation still marks its tab, with the limit's own glyph.
#[test]
fn a_usage_limited_main_conversation_marks_its_tab() {
    let (mut runtime, handle) = frame_cost::live_runtime(&[]);
    let mut snapshot = runtime.snapshot.as_ref().clone();
    snapshot.subagents = vec![child("only-worker", ToolStatus::Succeeded, false)];
    snapshot.error = Some(quota("1:30pm", "parent-tab"));
    snapshot.generation += 1;
    handle.publish_snapshot_for_test(snapshot);
    runtime.usage_limit = judged_limit();
    runtime.refresh();
    assert_eq!(
        runtime.parent_tab_state(),
        Some((Icon::UsageLimit, "Out of usage".to_owned()))
    );
}

/// A usage limit the transcript records but the conversation no longer
/// reports has lapsed: its notice stays, but is no longer current, so its
/// mark is not drawn in the attention tone.
#[test]
fn a_recorded_usage_limit_is_current_only_while_reported() {
    let text = quota("1:30pm", "lapsed");
    let (mut runtime, handle) =
        frame_cost::live_runtime(&[provider_error("limit", Provider::Claude, &text)]);
    let mut snapshot = runtime.snapshot.as_ref().clone();
    snapshot.error = Some(text);
    snapshot.generation += 1;
    handle.publish_snapshot_for_test(snapshot.clone());
    runtime.refresh();
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    assert!(runtime.failure_ui.incidents[0].current());
    snapshot.error = None;
    snapshot.generation += 1;
    handle.publish_snapshot_for_test(snapshot);
    runtime.refresh();
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    assert!(!runtime.failure_ui.incidents[0].current());
}

#[test]
fn one_working_child_remains_in_the_footer_while_the_parent_waits_or_is_blocked() {
    let (mut runtime, handle) = frame_cost::live_runtime(&[]);
    let mut snapshot = runtime.snapshot.as_ref().clone();
    snapshot.subagents = vec![child("only-worker", ToolStatus::Running, false)];
    let publish_to = |runtime: &mut Runtime, snapshot: &mut chat::Snapshot| {
        snapshot.generation += 1;
        handle.publish_snapshot_for_test(snapshot.clone());
        runtime.refresh();
        runtime.conversation_status(false)
    };
    let mut publish = |snapshot: &mut chat::Snapshot| publish_to(&mut runtime, snapshot);
    assert_eq!(
        publish(&mut snapshot),
        (Some(Icon::AgentWorking), "1 subagent working".into())
    );

    snapshot.waiting = true;
    let parent_and_child = (
        Some(Icon::AgentWorking),
        "Waiting for your input · 1 subagent working".to_owned(),
    );
    assert_eq!(publish(&mut snapshot), parent_and_child);
    snapshot.detail = "Background command completed".into();
    assert_eq!(publish(&mut snapshot), parent_and_child);

    // A provider question can be present without setting the parent scalar.
    snapshot.waiting = false;
    snapshot.requests.push(chat::Request {
        kind: chat::RequestKind::Question,
        id: "parent-question".into(),
        title: "Choose the next step".into(),
        description: "The child is independently still working".into(),
        fields: Vec::new(),
        actions: Vec::new(),
        subject: None,
    });
    assert_eq!(
        publish(&mut snapshot),
        (
            Some(Icon::AgentWorking),
            "Waiting for your answer · 1 subagent working".to_owned(),
        )
    );

    // A usage limit stops the parent while its child works on. The limit
    // outranks the child's work, as it does on the tab; the child is named.
    let question = snapshot.requests.pop().expect("the parent's question");
    snapshot.error = Some(quota("1:30pm", "single-child-parent"));
    runtime.usage_limit = judged_limit();
    let mut publish = |snapshot: &mut chat::Snapshot| publish_to(&mut runtime, snapshot);
    assert_eq!(
        publish(&mut snapshot),
        (
            Some(Icon::UsageLimit),
            "Out of usage · 1 subagent working".into(),
        )
    );
    snapshot.subagents[0].waiting = true;
    assert_eq!(
        publish(&mut snapshot),
        (
            Some(Icon::UsageLimit),
            "Out of usage · 1 subagent waiting".into(),
        )
    );
    snapshot.subagents[0].status = ToolStatus::Succeeded;
    snapshot.subagents[0].waiting = false;
    assert_eq!(
        publish(&mut snapshot),
        (Some(Icon::UsageLimit), "Out of usage".into())
    );
    // A question outranks the limit, as on the tab.
    snapshot.requests.push(question);
    assert_eq!(
        publish(&mut snapshot),
        (Some(Icon::Question), "Waiting for your answer".into())
    );
    snapshot.error = None;
    runtime.usage_limit = None;
    let mut publish = |snapshot: &mut chat::Snapshot| publish_to(&mut runtime, snapshot);
    for status in [
        ToolStatus::Succeeded,
        ToolStatus::Stopped,
        ToolStatus::Ended,
    ] {
        snapshot.subagents[0].status = status;
        assert_eq!(
            publish(&mut snapshot),
            (Some(Icon::Question), "Waiting for your answer".into())
        );
    }
    snapshot.subagents[0].status = ToolStatus::Running;
    snapshot.subagents[0].waiting = true;
    assert_eq!(
        publish(&mut snapshot),
        (
            Some(Icon::Question),
            "Waiting for your answer · 1 subagent waiting".into()
        )
    );
    snapshot.requests.clear();
    assert_eq!(
        publish(&mut snapshot),
        (Some(Icon::AgentWaiting), "1 subagent waiting".into())
    );
}

/// A question is said over a failure the turn went on past, except one that
/// keeps its answer from going anywhere.
#[test]
fn a_failure_does_not_hide_that_the_chat_asks_something() {
    for (error, failed, asking) in [
        (
            "connection reset by peer",
            "Connection interrupted",
            (Some(Icon::Question), "Waiting for your answer".to_owned()),
        ),
        (
            "authentication_error: invalid credentials",
            "Sign-in required",
            (Some(Icon::AgentWorking), "Sign-in required".to_owned()),
        ),
    ] {
        let (mut runtime, handle) = frame_cost::live_runtime(&[]);
        let mut snapshot = runtime.snapshot.as_ref().clone();
        snapshot.generation += 1;
        snapshot.busy = true;
        snapshot.error = Some(error.into());
        handle.publish_snapshot_for_test(snapshot.clone());
        runtime.refresh();
        assert_eq!(
            runtime.conversation_status(false),
            (Some(Icon::AgentWorking), failed.to_owned())
        );
        snapshot.generation += 1;
        snapshot.requests.push(chat::Request {
            kind: chat::RequestKind::Question,
            id: "question".into(),
            title: "Which database?".into(),
            description: String::new(),
            fields: Vec::new(),
            actions: Vec::new(),
            subject: None,
        });
        handle.publish_snapshot_for_test(snapshot);
        runtime.refresh();
        assert_eq!(runtime.conversation_status(false), asking);
    }
}

#[test]
fn mixed_blocked_waiting_and_working_children_do_not_hide_real_work_or_clear_parent_failure() {
    let (mut runtime, handle) = frame_cost::live_runtime(&[]);
    let mut snapshot = runtime.snapshot.as_ref().clone();
    snapshot.generation += 1;
    snapshot.error = Some(quota("1:30pm", "parent"));
    snapshot.subagents = vec![
        child("running", ToolStatus::Running, false),
        child("waiting", ToolStatus::Running, true),
        child("failed", ToolStatus::Failed, false),
    ];
    handle.publish_snapshot_for_test(snapshot.clone());
    runtime.usage_limit = judged_limit();
    runtime.refresh();
    let (icon, status) = runtime.conversation_status(false);
    assert_eq!(icon, Some(Icon::UsageLimit), "as its tab marks it");
    for text in [
        "Out of usage",
        "1 subagent working",
        "1 waiting",
        "1 failed:",
    ] {
        assert!(status.contains(text), "{status}");
    }
    snapshot.generation += 1;
    snapshot.detail = "Background command completed".into();
    handle.publish_snapshot_for_test(snapshot.clone());
    runtime.refresh();
    assert_eq!(runtime.conversation_status(false).1, status);
    snapshot.generation += 1;
    snapshot.subagents[0].status = ToolStatus::Succeeded;
    handle.publish_snapshot_for_test(snapshot);
    runtime.refresh();
    let (icon, status) = runtime.conversation_status(false);
    assert_ne!(icon, Some(Icon::AgentWorking));
    assert!(status.contains("Out of usage"));
    assert!(!status.contains("working"));
}

#[test]
fn generic_local_error_does_not_mask_an_active_provider_failure_in_the_footer() {
    let local =
        "The image insertion point changed while loading. Attach the image again at the new caret.";
    let local_capacity = "overloaded_error: provider temporarily at capacity";
    // A usage limit the daemon judges is said as its tab says it, ahead of
    // any local failure; the others keep their precedence.
    for (provider_error, label, limited) in [
        (quota("1:30pm", "snapshot-quota"), "Out of usage", true),
        (
            "authentication_error: invalid credentials".into(),
            "Sign-in required",
            false,
        ),
        (
            "connection reset by peer".into(),
            "Connection interrupted",
            false,
        ),
    ] {
        let icon = Some(if limited {
            Icon::UsageLimit
        } else {
            Icon::AgentWorking
        });
        let (mut runtime, handle) = frame_cost::live_runtime(&[]);
        let mut snapshot = runtime.snapshot.as_ref().clone();
        snapshot.generation += 1;
        snapshot.error = Some(provider_error.clone());
        snapshot.subagents = vec![child("independent-worker", ToolStatus::Running, false)];
        runtime.error = Some(local.into());
        if limited {
            runtime.usage_limit = judged_limit();
        }
        handle.publish_snapshot_for_test(snapshot.clone());
        runtime.refresh();
        assert_eq!(
            runtime.conversation_status(false),
            (icon, format!("{label} · 1 subagent working"))
        );
        let details: Vec<_> = runtime
            .failure_ui
            .incidents
            .iter()
            .filter_map(|incident| runtime.failure_details(&incident.key))
            .collect();
        assert!(details.iter().any(|raw| raw == local));
        assert!(details.iter().any(|raw| raw == &provider_error));

        // A recognized local failure keeps its existing precedence. The
        // independent provider incident and exact original remain available.
        runtime.error = Some(local_capacity.into());
        runtime.reconcile_failure_ui();
        assert_eq!(
            runtime.conversation_status(false),
            if limited {
                (icon, format!("{label} · 1 subagent working"))
            } else {
                (
                    Some(Icon::AgentWorking),
                    "Provider at capacity · 1 subagent working".into(),
                )
            }
        );
        assert!(runtime.failure_ui.incidents.iter().any(|incident| {
            runtime.failure_details(&incident.key).as_deref() == Some(provider_error.as_str())
        }));
        runtime.error = None;
        runtime.reconcile_failure_ui();
        assert_eq!(
            runtime.conversation_status(false),
            (icon, format!("{label} · 1 subagent working"))
        );

        // Clearing provider state must not promote a historical failure into
        // the active footer, whether a generic local error remains or not.
        runtime.error = Some(local.into());
        snapshot.generation += 1;
        snapshot.error = None;
        // The daemon judges a limit lifted once the provider stops reporting it.
        runtime.usage_limit = None;
        handle.publish_snapshot_for_test(snapshot.clone());
        runtime.refresh();
        assert_eq!(
            runtime.conversation_status(false),
            (Some(Icon::AgentWorking), "1 subagent working".into())
        );
        runtime.error = None;
        runtime.reconcile_failure_ui();
        snapshot.generation += 1;
        snapshot.subagents[0].status = ToolStatus::Succeeded;
        handle.publish_snapshot_for_test(snapshot);
        runtime.refresh();
        assert_eq!(runtime.conversation_status(false), (None, "Ready".into()));
    }
}

#[test]
fn local_error_set_change_and_clear_reconcile_without_a_snapshot_publication() {
    let (mut runtime, _) = frame_cost::live_runtime(&[]);
    assert!(runtime.failure_ui.incidents.is_empty());
    let generation = runtime.snapshot.generation;
    let first = quota("1:30pm", "local-first");
    runtime.error = Some(first.clone());
    assert!(runtime.reconcile_failure_ui());
    assert_eq!(runtime.snapshot.generation, generation);
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    let key = runtime.failure_ui.incidents[0].key.clone();
    assert_eq!(
        runtime.failure_details(&key).as_deref(),
        Some(first.as_str())
    );
    assert!(
        !runtime.reconcile_failure_ui(),
        "an unchanged local error must not invalidate every frame"
    );
    let changed = quota("2:30pm", "local-changed");
    runtime.error = Some(changed.clone());
    assert!(runtime.reconcile_failure_ui());
    assert_eq!(runtime.snapshot.generation, generation);
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    let changed_key = runtime.failure_ui.incidents[0].key.clone();
    assert_ne!(key, changed_key);
    assert!(runtime.failure_details(&key).is_none());
    assert_eq!(
        runtime.failure_details(&changed_key).as_deref(),
        Some(changed.as_str())
    );
    runtime.error = None;
    assert!(runtime.reconcile_failure_ui());
    assert!(runtime.failure_ui.incidents.is_empty());
    assert!(runtime.failure_details(&changed_key).is_none());
    assert!(!runtime.reconcile_failure_ui());
}

#[test]
fn historical_auth_diagnostics_survive_without_reactivating_recovery_after_new_work() {
    let raw = "Your access token could not be refreshed. Please sign in again.\nrequest-id: historical-auth";
    let (mut runtime, handle) = frame_cost::live_runtime(&[]);
    runtime.session.launch.provider = Provider::Codex;
    let mut snapshot = runtime.snapshot.as_ref().clone();
    snapshot.generation += 1;
    snapshot.items = vec![
        Arc::new(said("p1", Role::User, "Earlier request")),
        Arc::new(provider_error("auth-old", Provider::Codex, raw)),
        Arc::new(said("p2", Role::User, "A later request after recovery")),
        Arc::new(said("answer", Role::Assistant, "Retained successful work")),
    ];
    handle.publish_snapshot_for_test(snapshot.clone());
    runtime.refresh();
    let old = runtime.failure_ui.item("auth-old").unwrap();
    let old_key = old.key.clone();
    assert_eq!(old.kind, Some(chat::failure::FailureKind::Authentication));
    assert!(!old.active_recovery);
    assert!(runtime.auth_error().is_none());
    assert_eq!(runtime.failure_details(&old_key).as_deref(), Some(raw));
    snapshot.generation += 1;
    snapshot.error = Some(raw.into());
    handle.publish_snapshot_for_test(snapshot.clone());
    runtime.refresh();
    assert!(runtime.auth_error().is_some());
    assert!(!runtime.failure_ui.item("auth-old").unwrap().active_recovery);
    assert_eq!(
        runtime
            .failure_ui
            .incidents
            .iter()
            .filter(|incident| incident.active_recovery)
            .count(),
        1
    );
    snapshot.generation += 1;
    snapshot.error = None;
    handle.publish_snapshot_for_test(snapshot);
    runtime.refresh();
    assert!(runtime.auth_error().is_none());
    assert!(
        runtime
            .failure_ui
            .incidents
            .iter()
            .all(|incident| !incident.active_recovery)
    );
    assert_eq!(runtime.failure_details(&old_key).as_deref(), Some(raw));
}

/// Codex can word one refused sign-in one way in its reply and another in its
/// report. The card above the composer speaks for both, and the transcript
/// shows neither, so its Details hold each wording.
#[test]
fn a_sign_in_refused_in_two_wordings_is_one_failure_with_both_in_its_details() {
    let replied =
        "Your access token could not be refreshed. Please sign in again.\nrequest-id: replied";
    let reported = "Your access token could not be refreshed. Please log out and sign in again.\nrequest-id: reported";
    let (mut runtime, handle) = frame_cost::live_runtime(&[]);
    runtime.session.launch.provider = Provider::Codex;
    let mut snapshot = runtime.snapshot.as_ref().clone();
    snapshot.generation += 1;
    snapshot.items = vec![
        Arc::new(said("p1", Role::User, "A request")),
        Arc::new(provider_error("replied", Provider::Codex, replied)),
    ];
    snapshot.error = Some(reported.into());
    handle.publish_snapshot_for_test(snapshot.clone());
    runtime.refresh();
    let active: Vec<_> = runtime
        .failure_ui
        .incidents
        .iter()
        .filter(|incident| incident.active_recovery)
        .collect();
    assert_eq!(active.len(), 1);
    let details = runtime.failure_details(&active[0].key).unwrap();
    assert!(details.contains(replied), "{details}");
    assert!(details.contains(reported), "{details}");
    // Finding the refused reply in the transcript leads to the same card.
    assert_eq!(
        runtime.failure_ui.item("replied").unwrap().key,
        active[0].key
    );

    // Signed in again, the transcript keeps what it recorded.
    snapshot.generation += 1;
    snapshot.error = None;
    handle.publish_snapshot_for_test(snapshot);
    runtime.refresh();
    let kept = runtime.failure_ui.item("replied").unwrap();
    assert!(!kept.active_recovery);
    assert_eq!(runtime.failure_details(&kept.key).as_deref(), Some(replied));
}

#[test]
fn waiting_child_quota_detail_without_items_is_projected_and_does_not_hide_other_work() {
    let (mut runtime, handle) = frame_cost::live_runtime(&[]);
    let raw = quota("1:30pm", "waiting-child-only");
    let mut waiting = child("blocked-child", ToolStatus::Running, true);
    waiting.detail = raw.clone();
    let mut snapshot = runtime.snapshot.as_ref().clone();
    snapshot.generation += 1;
    snapshot.subagents = vec![waiting, child("active-child", ToolStatus::Running, false)];
    handle.publish_snapshot_for_test(snapshot);
    runtime.refresh();
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    let incident = &runtime.failure_ui.incidents[0];
    assert_eq!(
        incident.kind,
        Some(chat::failure::FailureKind::AccountLimit)
    );
    assert!(runtime.incident_has_child_detail(incident, "blocked-child"));
    assert_eq!(
        runtime.failure_details(&incident.key).as_deref(),
        Some(raw.as_str())
    );
    assert!(runtime.snapshot.subagents[0].items.is_empty());
    let (icon, status) = runtime.conversation_status(false);
    assert_eq!(icon, Some(Icon::AgentWorking));
    assert!(status.contains("1 subagent working"), "{status}");
    assert!(status.contains("1 waiting"), "{status}");
    assert!(runtime.error.is_none());
}

#[test]
fn held_child_diagnostic_controls_do_not_retarget_a_replacement_incident() {
    use iced::advanced::clipboard;
    use iced::runtime::user_interface::{Cache, UserInterface};
    let _context = text_copy::isolated_context();

    fn control_bounds(tree: &iced_accessibility::A11yTree, name: &str) -> iced::Rectangle {
        let matches: Vec<_> = a11y_nodes(tree)
            .filter(|node| {
                node.node().role() == iced_accessibility::accesskit::Role::Button
                    && node.node().label() == Some(name)
                    && !node.node().is_hidden()
            })
            .filter_map(|node| node.node().bounds())
            .collect();
        assert_eq!(matches.len(), 1, "one actual visible control: {name}");
        let bounds = matches[0];
        iced::Rectangle {
            x: bounds.x0 as f32,
            y: bounds.y0 as f32,
            width: (bounds.x1 - bounds.x0) as f32,
            height: (bounds.y1 - bounds.y0) as f32,
        }
    }

    for copy in [false, true] {
        for scenario in 0..4 {
            let replace_incident = scenario == 1;
            let replace_runtime = scenario == 3;
            let change_details = matches!(scenario, 1 | 2);
            let (original, replacement) = if scenario == 2 {
                // The reported reset defines this semantic incident. Its raw
                // request details can refresh without changing that identity.
                (quota("1:30pm", "first"), quota("1:30pm", "second"))
            } else {
                (
                    r#"{"request":"A"}"#.to_owned(),
                    r#"{"request":"B"}"#.to_owned(),
                )
            };
            let (mut live, handle) = frame_cost::live_runtime(&[]);
            let mut snapshot = live.snapshot.as_ref().clone();
            snapshot.generation += 1;
            let mut failed = child("same-child", ToolStatus::Failed, false);
            failed.description = "One failed child".into();
            failed.detail = original.clone();
            snapshot.subagents = vec![failed];
            handle.publish_snapshot_for_test(snapshot);
            live.refresh();

            let mut app = crate::app::tests::context_inspector_test_app(true);
            let mut target = mount_focused(&mut app, live);
            drop(app.handle_chat_ui(Action::SelectSubagent(target, Some("same-child".into()))));
            let live = chat_runtime(&app, target.card);
            assert_eq!(live.selected_subagent.as_deref(), Some("same-child"));
            assert!(live.snapshot.subagents[0].items.is_empty());
            assert_eq!(live.failure_ui.incidents.len(), 1);
            // Nothing dates the child's report, so its line and its controls
            // name the limit without a reset that may have passed.
            let summary =
                crate::app::chat_ui::limit_wait::limit_name(&live.failure_ui.incidents[0].summary)
                    .to_owned();
            if scenario != 2 {
                assert_eq!(summary, "Request failed");
            }
            let original_target = target;
            let original_key = live.failure_ui.incidents[0].key.clone();
            assert_eq!(
                live.failure_details(&original_key).as_deref(),
                Some(original.as_str())
            );

            // A notice offers Copy details once it is open.
            if copy {
                drop(app.handle_chat_ui(Action::ToggleFailure(target, original_key.clone())));
            }
            let mut renderer = crate::app::tests::headless_renderer();
            let size = iced::Size::new(640.0, 800.0);
            let mut ui = UserInterface::build(
                card_view(&app, target, 640.0),
                size,
                Cache::new(),
                &mut renderer,
            );
            let accessible = ui.a11y_nodes(iced::mouse::Cursor::Unavailable);
            // The notice's line is named by what happened, and by what to do
            // next while that holds.
            let name = if copy {
                format!("Copy original diagnostics for {summary}")
            } else {
                a11y_nodes(&accessible)
                    .filter_map(|node| node.node().label())
                    .find(|label| label.starts_with(summary.as_str()))
                    .unwrap_or_else(|| panic!("a line named for {summary}"))
                    .to_owned()
            };
            let bounds = control_bounds(&accessible, &name);
            let pointer = bounds.center();
            let mut messages = Vec::new();
            for event in [
                iced::Event::Mouse(iced::mouse::Event::CursorMoved { position: pointer }),
                iced::Event::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left)),
            ] {
                ui.update(
                    &[event],
                    iced::mouse::Cursor::Available(pointer),
                    &mut renderer,
                    &mut clipboard::Null,
                    &mut messages,
                );
            }
            assert!(!messages.iter().any(|message| matches!(
                message,
                Message::ChatUi(Action::ToggleFailure(..) | Action::CopyFailure(..))
            )));
            let cache = ui.into_cache();

            // Publish with the same heading/geometry and no transcript item
            // whose named anchor could otherwise discard the held press.
            // Only the chosen detail or runtime owner changes below.
            let mut snapshot = chat_runtime(&app, target.card).snapshot.as_ref().clone();
            snapshot.generation += 1;
            if change_details {
                snapshot.subagents[0].detail = replacement.clone();
            }
            handle.publish_snapshot_for_test(snapshot);
            app.chat_runtime_mut(target).unwrap().refresh();
            if replace_runtime {
                // A reopened/replaced runtime can expose identical diagnostics
                // in the same card. Its Target generation, rather than the
                // snapshot publication generation, owns the new interaction.
                let live = app.chat_runtime_mut(target).unwrap();
                live.target.generation += 1;
                target = live.target;
            }
            let live = chat_runtime(&app, target.card);
            assert_eq!(live.failure_ui.incidents.len(), 1);
            let current_key = live.failure_ui.incidents[0].key.clone();
            assert_eq!(original_key == current_key, !replace_incident);
            assert_eq!(
                live.failure_ui.expanded.contains(&current_key),
                copy && !replace_incident
            );
            if copy && replace_incident {
                // The replacement is open too, so a same-shaped Copy sits
                // under the held press.
                let live = app.chat_runtime_mut(target).unwrap();
                live.failure_ui.expanded.edit().insert(current_key.clone());
                live.refresh_failure_previews();
            }
            let live = chat_runtime(&app, target.card);
            assert_eq!(
                live.failure_details(&current_key).as_deref(),
                Some(if change_details {
                    replacement.as_str()
                } else {
                    original.as_str()
                })
            );

            let mut ui =
                UserInterface::build(card_view(&app, target, 640.0), size, cache, &mut renderer);
            assert_eq!(
                control_bounds(&ui.a11y_nodes(iced::mouse::Cursor::Unavailable), &name),
                bounds,
                "the release remains over the same-shaped replacement control"
            );
            messages.clear();
            ui.update(
                &[iced::Event::Mouse(iced::mouse::Event::ButtonReleased(
                    iced::mouse::Button::Left,
                ))],
                iced::mouse::Cursor::Available(pointer),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            let released_cache = ui.into_cache();
            let mut actions: Vec<_> = messages
                .into_iter()
                .filter_map(|message| match message {
                    Message::ChatUi(
                        action @ (Action::ToggleFailure(..) | Action::CopyFailure(..)),
                    ) => Some(action),
                    _ => None,
                })
                .collect();
            if replace_incident || replace_runtime {
                assert!(
                    actions.is_empty(),
                    "a held press must not invoke a replacement owner, copy={copy}, scenario={scenario}"
                );
                assert_eq!(
                    chat_runtime(&app, target.card)
                        .failure_ui
                        .expanded
                        .contains(&current_key),
                    copy
                );
                if replace_runtime {
                    // Also reject an already-queued action from the old
                    // runtime, even while its incident key remains current.
                    for stale in [
                        Action::ToggleFailure(original_target, original_key.clone()),
                        Action::CopyFailure(original_target, original_key.clone()),
                    ] {
                        assert_eq!(
                            app.handle_chat_ui(stale).units(),
                            0,
                            "an old runtime must not publish a clipboard effect"
                        );
                        assert_eq!(
                            chat_runtime(&app, target.card)
                                .failure_ui
                                .expanded
                                .contains(&current_key),
                            copy
                        );
                    }
                }
                // Cancelling an old press must leave the replacement usable.
                // Retain the real widget cache after release so this checks
                // recovery of the same mounted controls, not a fresh tree.
                let mut ui = UserInterface::build(
                    card_view(&app, target, 640.0),
                    size,
                    released_cache,
                    &mut renderer,
                );
                let pointer =
                    control_bounds(&ui.a11y_nodes(iced::mouse::Cursor::Unavailable), &name)
                        .center();
                let mut fresh_messages = Vec::new();
                for event in [
                    iced::Event::Mouse(iced::mouse::Event::CursorMoved { position: pointer }),
                    iced::Event::Mouse(iced::mouse::Event::ButtonPressed(
                        iced::mouse::Button::Left,
                    )),
                    iced::Event::Mouse(iced::mouse::Event::ButtonReleased(
                        iced::mouse::Button::Left,
                    )),
                ] {
                    ui.update(
                        &[event],
                        iced::mouse::Cursor::Available(pointer),
                        &mut renderer,
                        &mut clipboard::Null,
                        &mut fresh_messages,
                    );
                }
                drop(ui);
                actions = fresh_messages
                    .into_iter()
                    .filter_map(|message| match message {
                        Message::ChatUi(
                            action @ (Action::ToggleFailure(..) | Action::CopyFailure(..)),
                        ) => Some(action),
                        _ => None,
                    })
                    .collect();
                assert_eq!(actions.len(), 1, "replacement accepts a fresh click");
            } else {
                assert_eq!(actions.len(), 1, "same incident keeps its held press");
            }
            let action = actions.pop().unwrap();
            assert!(match &action {
                Action::CopyFailure(owner, key) if copy => *owner == target && key == &current_key,
                Action::ToggleFailure(owner, key) if !copy =>
                    *owner == target && key == &current_key,
                _ => false,
            });
            if copy {
                let task = app.handle_chat_ui(action);
                let contents =
                    crate::app::chat_ui::tests::answer_text_write(&mut app, task, Ok(()));
                assert!(matches!(
                    chat_runtime(&app, target.card).details_copy_state(&current_key),
                    text_copy::CopyState::Copied
                ));
                assert_eq!(
                    contents,
                    if change_details {
                        replacement.as_str()
                    } else {
                        original.as_str()
                    }
                );
            } else {
                drop(app.handle_chat_ui(action));
                assert!(
                    chat_runtime(&app, target.card)
                        .failure_ui
                        .expanded
                        .contains(&current_key)
                );
            }
        }
    }
}

#[test]
fn retained_unknown_carrier_block_does_not_keep_an_obsolete_classified_sibling() {
    for selected_child in [false, true] {
        for remove_cause in [false, true] {
            let (mut runtime, handle) = frame_cost::live_runtime(&[]);
            let carrier = "44444444-4444-4444-8444-444444444444";
            let raw_id = format!("{carrier}:0");
            let cause_id = format!("{carrier}:1");
            let raw = "HTTP 429\nOriginal request body: {\"input\":\"disposable raw data\"}";
            let old_cause = quota("1:30pm", "obsolete-cause");
            let raw_item = Arc::new(provider_error(&raw_id, Provider::Claude, raw));
            let cause_item = Arc::new(provider_error(&cause_id, Provider::Claude, &old_cause));
            let mut snapshot = runtime.snapshot.as_ref().clone();
            snapshot.generation += 1;
            let items = vec![raw_item.clone(), cause_item];
            if selected_child {
                let mut agent = child("cache-child", ToolStatus::Failed, false);
                agent.items = items;
                snapshot.subagents = vec![agent];
                runtime.selected_subagent = Some("cache-child".into());
            } else {
                snapshot.items = items;
            }
            handle.publish_snapshot_for_test(snapshot.clone());
            runtime.refresh();
            assert_eq!(runtime.failure_ui.incidents.len(), 1);
            assert_eq!(
                runtime.failure_ui.incidents[0].kind,
                Some(chat::failure::FailureKind::AccountLimit)
            );
            let obsolete_key = runtime.failure_ui.incidents[0].key.clone();
            let new_cause = "Connection reset by peer\nrequest-id: replacement-cause";
            let mut current_items = vec![raw_item.clone()];
            if !remove_cause {
                current_items.push(Arc::new(provider_error(
                    &cause_id,
                    Provider::Claude,
                    new_cause,
                )));
            }
            if selected_child {
                snapshot.subagents[0].items = current_items;
            } else {
                snapshot.items = current_items;
            }
            snapshot.generation += 1;
            handle.publish_snapshot_for_test(snapshot);
            runtime.refresh();
            let retained = if selected_child {
                &runtime.snapshot.subagents[0].items[0]
            } else {
                &runtime.snapshot.items[0]
            };
            assert!(Arc::ptr_eq(retained, &raw_item));
            assert_eq!(runtime.failure_ui.incidents.len(), 1);
            let current = &runtime.failure_ui.incidents[0];
            assert_ne!(current.key, obsolete_key);
            assert_eq!(
                current.kind,
                (!remove_cause).then_some(chat::failure::FailureKind::Connection)
            );
            assert!(runtime.failure_details(&obsolete_key).is_none());
            let expected = if remove_cause {
                raw.to_owned()
            } else {
                format!("{raw}\n\n---\n\n{new_cause}")
            };
            assert_eq!(
                runtime.failure_details(&current.key).as_deref(),
                Some(expected.as_str())
            );
            assert!(
                !runtime
                    .failure_details(&current.key)
                    .unwrap()
                    .contains(&old_cause)
            );
        }
    }
}

#[test]
fn expanded_diagnostic_preview_and_copy_follow_changed_sources_with_the_same_key_and_query() {
    // Item Arc replacement and mutable Snapshot/child detail sources all need
    // fresh preview bytes even when semantic reset, item ID and Find stay put.
    for source in ["item", "snapshot", "child-detail"] {
        let (mut runtime, handle) = frame_cost::live_runtime(&[]);
        let raw_before = format!("{}\nOLD_VIEW_λ", quota("1:30pm", "before"));
        let raw_after = format!("{}\nNEW_VIEW_λ", quota("1:30pm", "after"));
        let id = "55555555-5555-4555-8555-555555555555:0";
        let before_item = Arc::new(provider_error(id, Provider::Claude, &raw_before));
        let mut snapshot = runtime.snapshot.as_ref().clone();
        snapshot.generation += 1;
        match source {
            "item" => snapshot.items = vec![before_item.clone()],
            "snapshot" => snapshot.error = Some(raw_before.clone()),
            _ => {
                let mut agent = child("preview-child", ToolStatus::Running, true);
                agent.detail = raw_before.clone();
                snapshot.subagents = vec![agent];
                runtime.selected_subagent = Some("preview-child".into());
            }
        }
        handle.publish_snapshot_for_test(snapshot.clone());
        runtime.refresh();
        assert_eq!(runtime.failure_ui.incidents.len(), 1);
        let key = runtime.failure_ui.incidents[0].key.clone();
        runtime.find = Some("VIEW_".into());
        runtime.failure_ui.expanded.edit().insert(key.clone());
        runtime.cache_failure_preview(&key);
        assert_eq!(runtime.failure_preview(&key).unwrap().0, raw_before);
        assert_eq!(
            runtime.failure_details(&key).as_deref(),
            Some(raw_before.as_str())
        );
        let revision = runtime.failure_ui.revision;
        match source {
            "item" => {
                snapshot.items = vec![Arc::new(provider_error(id, Provider::Claude, &raw_after))]
            }
            "snapshot" => snapshot.error = Some(raw_after.clone()),
            _ => snapshot.subagents[0].detail = raw_after.clone(),
        }
        snapshot.generation += 1;
        handle.publish_snapshot_for_test(snapshot);
        runtime.refresh();
        assert_eq!(runtime.failure_ui.incidents.len(), 1);
        assert_eq!(runtime.failure_ui.incidents[0].key, key);
        assert_ne!(
            runtime.failure_ui.revision, revision,
            "changed {source} bytes must invalidate their preview"
        );
        assert!(runtime.failure_ui.expanded.contains(&key));
        assert_eq!(runtime.find.as_deref(), Some("VIEW_"));
        let (preview, omitted) = runtime.failure_preview(&key).unwrap();
        assert!(preview.len() <= 8192);
        assert!(
            !omitted,
            "these small originals must all fit in the preview"
        );
        let expected_copy = if source == "snapshot" {
            // refresh archives each distinct provider error via note(). The
            // current source is new, while both original diagnostics remain.
            assert_eq!(runtime.snapshot.error.as_deref(), Some(raw_after.as_str()));
            assert!(runtime.failures.iter().any(|note| note.text == *raw_before));
            assert!(runtime.failures.iter().any(|note| note.text == *raw_after));
            assert!(preview.contains(&raw_before));
            assert!(
                preview.contains(&raw_after),
                "the current error must not be hidden by an older Find match"
            );
            format!("{raw_before}\n\n---\n\n{raw_after}")
        } else {
            assert_eq!(preview, raw_after);
            assert!(!preview.contains("OLD_VIEW_λ"));
            raw_after.clone()
        };
        assert_eq!(
            runtime.failure_details(&key).as_deref(),
            Some(expected_copy.as_str())
        );
        if source == "item" {
            assert!(!Arc::ptr_eq(&before_item, &runtime.snapshot.items[0]));
            assert_eq!(
                chat::failure::provider_error_text(Provider::Claude, &before_item),
                Some(raw_before.as_str())
            );
            assert_eq!(
                runtime
                    .item_copy_text(CopyPart::Text, &runtime.snapshot.items[0].content)
                    .unwrap(),
                format!("Provider request failed\n\n{raw_after}")
            );
        }
    }
}

fn task_report(id: &str, summary: String, body: String) -> chat::Item {
    chat::Item {
        id: id.into(),
        role: Role::User,
        at: None,
        started_at: None,
        content: ItemContent::Delivery {
            kind: chat::DeliveryKind::Report,
            from: String::new(),
            sender: "task-report-sender".into(),
            summary,
            body,
        },
    }
}

#[derive(Default)]
struct ReportSurface {
    text: Vec<String>,
    accessible: Vec<String>,
}

impl Operation for ReportSurface {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }
    fn text(&mut self, _: Option<&widget::Id>, _: iced::Rectangle, text: &str) {
        self.text.push(text.to_owned());
    }
    fn custom(
        &mut self,
        _: Option<&widget::Id>,
        _: iced::Rectangle,
        state: &mut dyn std::any::Any,
    ) {
        if let Some(prose) = state.downcast_ref::<selectable_prose::State>() {
            self.text.push(prose.plain.to_string());
        }
    }
}

fn report_surface(runtime: &Runtime, id: &str) -> ReportSurface {
    let renderer = crate::app::tests::headless_renderer();
    let item = runtime.active_item(id).expect("current report source");
    let mut element = runtime.delivery_view(
        item,
        &runtime.presentation_cache()[id],
        design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT),
    );
    let (mut tree, node) = laid_out(&mut element, &renderer, iced::Size::new(360.0, 12000.0));
    let mut result = operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        ReportSurface::default(),
    );
    let accessible =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, iced::mouse::Cursor::Unavailable);
    result.accessible = a11y_nodes(&accessible)
        .flat_map(|node| [node.node().label(), node.node().value()])
        .flatten()
        .map(str::to_owned)
        .collect();
    result
}

/// The action of the message's own Copy, the one every message in the
/// timeline offers among the actions beneath it, as a click on it sends.
fn message_copy_action(runtime: &Runtime, id: &str) -> Action {
    let item = runtime.active_item(id).expect("current delivery source");
    let mut footer = runtime.message_copy(item);
    let renderer = crate::app::tests::headless_renderer();
    let mut tree = Tree::new(footer.as_widget());
    let size = iced::Size::new(520.0, 100.0);
    let node = footer.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, size),
    );
    let accessible =
        footer
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, iced::mouse::Cursor::Unavailable);
    let bounds = a11y_nodes(&accessible)
        .find(|node| node.node().label() == Some("Copy this message"))
        .expect("the message's actions include Copy")
        .node()
        .bounds()
        .unwrap();
    let cursor = iced::mouse::Cursor::Available(centre(bounds));
    let mut messages = Vec::new();
    for event in [
        iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left),
        iced::mouse::Event::ButtonReleased(iced::mouse::Button::Left),
    ] {
        footer.as_widget_mut().update(
            &mut tree,
            &iced::Event::Mouse(event),
            Layout::new(&node),
            cursor,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut iced::advanced::Shell::new(&mut messages),
            &iced::Rectangle::with_size(size),
        );
    }
    assert_eq!(messages.len(), 1);
    let Message::ChatUi(action) = messages.pop().unwrap() else {
        panic!("Copy must dispatch a chat action");
    };
    action
}

/// What a copy task writes to the clipboard.
fn clipboard_write(copy: Task<Message>) -> String {
    use iced::futures::StreamExt;
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(async {
            let mut effects = iced::runtime::task::into_stream(copy).expect("actual Copy action");
            tokio::time::timeout(Duration::from_secs(1), async {
                while let Some(effect) = effects.next().await {
                    if let iced::runtime::Action::Clipboard(
                        iced::runtime::clipboard::Action::Write { contents, .. },
                    ) = effect
                    {
                        return contents;
                    }
                }
                panic!("the message's Copy must write to the clipboard");
            })
            .await
            .expect("bounded clipboard effect")
        })
}

/// No bespoke copy button sits in a delivery's body: copying is the
/// message's own Copy, among its actions.
fn assert_no_body_copy_button(surface: &ReportSurface) {
    assert!(
        !surface.text.iter().any(|text| text.starts_with("Copy ")),
        "{:?}",
        surface.text
    );
}

/// The provider's address for a delivery's sender is never drawn.
fn assert_no_sender_address(surface: &ReportSurface, address: &str) {
    assert!(
        !surface
            .text
            .iter()
            .chain(&surface.accessible)
            .any(|text| text.contains(address) || text.starts_with("Sender")),
        "{:?} / {:?}",
        surface.text,
        surface.accessible
    );
}

#[test]
fn task_reports_preview_short_and_huge_bodies_without_losing_outcome_or_exact_copy() {
    let long_name =
        "Review implementation and ownership with a deliberately long task name ".repeat(8);
    for (outcome, body) in [
        (
            " finished",
            "SHORT_REPORT_BODY quota exceeded is quoted task output, not a parent failure."
                .to_owned(),
        ),
        (
            " failed",
            format!(
                "HUGE_RAW_REPORT_BODY\n{}\nHUGE_REPORT_END",
                "{\"request\":\"quota exceeded\",\"raw\":true}\n".repeat(60_000)
            ),
        ),
        (
            " was stopped",
            "STOPPED_REPORT_BODY with raw diagnostics".to_owned(),
        ),
    ] {
        let heading = format!("Agent \"{long_name}\"{outcome}");
        // The row reads the name as one line of words, which drops the
        // space the repeated name ends in; Copy keeps the heading as sent.
        let name = long_name.trim();
        let shown_heading = format!("Agent \"{name}\"{outcome}");
        if outcome == " failed" {
            assert!(
                body.len() >= 2 * 1024 * 1024,
                "exercise a genuinely huge raw report"
            );
        }
        let report = task_report("task-report", heading.clone(), body.clone());
        let (runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&report));
        let target = runtime.target;
        let original = runtime.snapshot.items[0].clone();
        assert!(
            runtime.failure_ui.incidents.is_empty(),
            "report prose is not a provider error carrier"
        );
        let cached = &runtime.cache["task-report"];
        assert!(cached.markdown.items().is_empty());
        assert!(cached.fences.is_empty());
        assert!(!cached.source.provisional());
        assert_eq!(cached.source.retained_tail_capacity(), 0);
        let surface = report_surface(&runtime, "task-report");
        // Its accessible name goes on to the start of the report, as the
        // row does.
        let start = super::super::coordination::message_preview(&body);
        assert!(
            surface
                .accessible
                .contains(&format!("Show delivery details: {shown_heading}: {start}")),
            "{:?}",
            surface.accessible
        );
        // A closed report is a line of the timeline, like a closed step: its
        // message actions come with its detail, and their Copy publishes the
        // original bytes below.
        assert!(
            !surface.accessible.contains(&"Copy this message".to_owned()),
            "a closed report reserves no action footer"
        );
        // The row names the agent, without the heading's "Agent" and
        // quotes, which its tooltip and accessible name keep, then starts
        // on what it reported, as a message's row does.
        let marker = body.split_whitespace().next().unwrap();
        let lines: Vec<&String> = surface
            .text
            .iter()
            .filter(|text| text.starts_with(&format!("{name}: ")))
            .collect();
        assert_eq!(
            lines.len(),
            1,
            "the single-line row keeps its source for overflow fading: {lines:?}"
        );
        assert!(
            lines[0].starts_with(&format!("{name}: {marker}")) && !lines[0].contains('\n'),
            "{lines:?}"
        );
        assert_eq!(
            surface
                .text
                .iter()
                .filter(|text| text.as_str() == outcome.trim())
                .count(),
            0,
            "a name too long for the pane keeps the room its outcome would take, \
             and the outcome is still read in the row's accessible name"
        );
        assert_no_body_copy_button(&surface);
        assert_no_sender_address(&surface, "task-report-sender");
        let end = body.split_whitespace().last().unwrap();
        assert!(
            body.len() < 1024 * 1024
                || !surface
                    .text
                    .iter()
                    .chain(&surface.accessible)
                    .any(|text| text.contains(end)),
            "only the start of a huge report is read into its row"
        );
        let copy = message_copy_action(&runtime, "task-report");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.cards
            .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
        let copied = clipboard_write(app.handle_chat_ui(copy));
        assert_eq!(copied, format!("{heading}\n\n{body}"));
        let live = app.chat_runtime_mut(target).unwrap();
        assert!(Arc::ptr_eq(&original, &live.snapshot.items[0]));
        assert_eq!(live.snapshot.items[0].as_ref(), &report);
        assert!(
            live.cache["task-report"].markdown.items().is_empty(),
            "Copy must not parse hidden Markdown"
        );
    }
}

/// A delivery with nothing to open is only its row, so the row itself
/// offers the message's copy and time on hover, as any message does, and
/// reserves the room for them in the transcript and in an agent's.
#[test]
fn a_delivery_that_cannot_open_keeps_its_copy_and_time() {
    // Its sender's address is no detail to open: only a body is.
    let quiet = task_report(
        "quiet-report",
        "Agent \"Quiet\" finished".into(),
        String::new(),
    );
    let (runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&quiet));
    let surface = report_surface(&runtime, "quiet-report");
    assert!(
        !surface
            .accessible
            .iter()
            .any(|text| text.starts_with("Show delivery details")),
        "nothing to open: {:?}",
        surface.accessible
    );
    assert!(
        surface.accessible.contains(&"Copy this message".to_owned()),
        "{:?}",
        surface.accessible
    );
    assert!(runtime.delivery_carries_actions(runtime.active_item("quiet-report").unwrap()));
}

/// An agent that ended with nothing to report arrives as a notice under a
/// report's heading. Its row names the agent and its outcome as a report's
/// does, not the provider's `Agent "…"` wording, and, having nothing to
/// open, keeps its copy and time.
#[test]
fn an_agent_notice_reads_as_its_report() {
    let mut notice = task_report(
        "quiet-notice",
        "Agent \"Quiet\" finished".into(),
        String::new(),
    );
    if let ItemContent::Delivery { kind, .. } = &mut notice.content {
        *kind = chat::DeliveryKind::Notice;
    }
    let (runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&notice));
    let surface = report_surface(&runtime, "quiet-notice");
    assert!(
        surface.text.contains(&"Quiet".to_owned()),
        "{:?}",
        surface.text
    );
    // Its outcome is the mark beside its time, which names it in words.
    assert!(
        surface.accessible.contains(&"finished".to_owned()),
        "{:?}",
        surface.accessible
    );
    assert!(
        !surface.text.iter().any(|text| text.contains("Agent \"")),
        "{:?}",
        surface.text
    );
    assert!(
        surface.accessible.contains(&"Copy this message".to_owned()),
        "{:?}",
        surface.accessible
    );
}

#[test]
fn report_details_and_late_find_prepare_original_markdown_and_restore_disclosure() {
    let needle = "REPORT_LATE_FIND_NEEDLE";
    let body = format!(
        "# Full Markdown report\n\n{}\n```rust\nlet report_value = 7;\n```\n\n{needle}\n",
        "A report paragraph with quoted quota exceeded diagnostic prose.\n\n".repeat(48)
    );
    let heading = "Agent \"Detailed review\" finished";
    for selected_child in [false, true] {
        let report = task_report("disclosed-report", heading.into(), body.clone());
        let (mut runtime, handle) = frame_cost::live_runtime(if selected_child {
            &[]
        } else {
            std::slice::from_ref(&report)
        });
        if selected_child {
            let mut snapshot = runtime.snapshot.as_ref().clone();
            snapshot.generation += 1;
            let mut agent = child("report-child", ToolStatus::Succeeded, false);
            agent.items = vec![Arc::new(report.clone())];
            snapshot.subagents = vec![agent];
            handle.publish_snapshot_for_test(snapshot);
            runtime.refresh();
        }
        let target = runtime.target;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.cards
            .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
        if selected_child {
            drop(app.handle_chat_ui(Action::SelectSubagent(target, Some("report-child".into()))));
        }
        let original = app
            .chat_runtime_mut(target)
            .unwrap()
            .active_item("disclosed-report")
            .unwrap()
            .clone();
        for temporary_find in [false, true] {
            if temporary_find {
                drop(find_navigation::find_for_test(
                    &mut app,
                    target,
                    needle.into(),
                ));
            } else {
                drop(app.handle_chat_ui(Action::Toggle(target, "disclosed-report".into())));
            }
            let live = app.chat_runtime_mut(target).unwrap();
            preparation::drain_fixture(live);
            assert!(
                live.item_expanded("disclosed-report"),
                "child={selected_child}, Find={temporary_find}"
            );
            let cached = &live.presentation_cache()["disclosed-report"];
            assert!(
                !cached.markdown.items().is_empty(),
                "explicit disclosure must prepare original Markdown"
            );
            assert!(
                !cached.fences.is_empty(),
                "the original fenced code block is prepared too"
            );
            assert!(!cached.source.provisional());
            let surface = report_surface(live, "disclosed-report");
            assert_eq!(
                surface
                    .text
                    .iter()
                    .filter(|text| text.as_str() == "Detailed review")
                    .count(),
                1,
                "expansion retains one title rather than repeating the full heading"
            );
            // The outcome is marked beside the time, and named in words to
            // assistive technology, never repeated as text.
            assert!(!surface.text.iter().any(|text| text == "finished"));
            assert!(
                surface
                    .accessible
                    .iter()
                    .any(|label| label.contains("finished")),
                "{:?}",
                surface.accessible
            );
            // Open, the report carries the message's actions, whose Copy is
            // the only one: no button of its own repeats it in the body, and
            // the sender's address is not shown.
            assert!(surface.accessible.contains(&"Copy this message".to_owned()));
            assert_no_body_copy_button(&surface);
            assert_no_sender_address(&surface, "task-report-sender");
            assert!(
                surface.text.iter().any(|text| text.contains(needle)),
                "the late body match must actually be rendered"
            );
            assert!(
                surface
                    .accessible
                    .contains(&format!("Hide delivery details: {heading}"))
            );
            assert!(live.failure_ui.incidents.is_empty());
            if temporary_find {
                assert!(!live.find_matches.is_empty());
                drop(app.handle_chat_ui(Action::CloseFind(target)));
            } else {
                drop(app.handle_chat_ui(Action::Toggle(target, "disclosed-report".into())));
            }
            let live = app.chat_runtime_mut(target).unwrap();
            assert!(!live.item_expanded("disclosed-report"));
            let cached = &live.presentation_cache()["disclosed-report"];
            assert!(
                cached.markdown.items().is_empty(),
                "collapse releases parsed report Markdown"
            );
            assert!(cached.fences.is_empty());
            assert!(!cached.source.provisional());
            assert_eq!(cached.source.retained_tail_capacity(), 0);
            let collapsed = report_surface(live, "disclosed-report");
            assert!(
                !collapsed
                    .accessible
                    .contains(&"Copy this message".to_owned()),
                "closing the detail takes its actions with it"
            );
            assert!(
                !collapsed
                    .text
                    .iter()
                    .chain(&collapsed.accessible)
                    .any(|text| text.contains(needle))
            );
            assert!(Arc::ptr_eq(
                &original,
                live.active_item("disclosed-report").unwrap()
            ));
            assert_eq!(
                live.item_copy_text(CopyPart::Text, &original.content),
                Some(format!("{heading}\n\n{body}"))
            );
        }
        // The sender's opaque address is not shown, so Find neither matches
        // it nor opens the report to reveal it.
        let sender_suffix = "report-sender";
        assert!(!heading.contains(sender_suffix) && !body.contains(sender_suffix));
        drop(find_navigation::find_for_test(
            &mut app,
            target,
            sender_suffix.into(),
        ));
        let live = app.chat_runtime_mut(target).unwrap();
        preparation::drain_fixture(live);
        assert!(live.find_matches.is_empty());
        assert!(!live.item_expanded("disclosed-report"));
        assert_no_sender_address(&report_surface(live, "disclosed-report"), sender_suffix);
        drop(app.handle_chat_ui(Action::CloseFind(target)));
        assert!(
            !app.chat_runtime_mut(target)
                .unwrap()
                .item_expanded("disclosed-report")
        );

        // Search restores its own temporary disclosure, never a reader's
        // explicit Details choice, even when no publication arrives.
        drop(app.handle_chat_ui(Action::Toggle(target, "disclosed-report".into())));
        drop(find_navigation::find_for_test(
            &mut app,
            target,
            needle.into(),
        ));
        drop(app.handle_chat_ui(Action::CloseFind(target)));
        let live = app.chat_runtime_mut(target).unwrap();
        preparation::drain_fixture(live);
        assert!(live.item_expanded("disclosed-report"));
        assert!(
            !live.presentation_cache()["disclosed-report"]
                .markdown
                .items()
                .is_empty()
        );
        assert!(Arc::ptr_eq(
            &original,
            live.active_item("disclosed-report").unwrap()
        ));
    }
}

#[test]
fn a_find_keystroke_searches_once_and_revisits_only_the_reports_it_revealed() {
    let needle = "ONE_REPORT_NEEDLE";
    let reports: Vec<_> = (0..24)
        .map(|index| {
            let body = if index == 7 {
                format!("Report {index} body.\n\n{needle}\n")
            } else {
                format!("Report {index} body.\n")
            };
            task_report(&format!("report-{index}"), format!("Report {index}"), body)
        })
        .collect();
    let (runtime, _handle) = frame_cost::live_runtime(&reports);
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    drop(find_navigation::find_for_test(
        &mut app,
        target,
        needle.into(),
    ));
    let live = app.chat_runtime_mut(target).unwrap();
    preparation::drain_fixture(live);
    assert!(live.item_expanded("report-7"), "Find reveals its match");
    assert!(
        live.presentation_cache().len() > 1,
        "the cache holds more reports than the one Find revealed"
    );
    assert!(
        !live.presentation_cache()["report-7"]
            .markdown
            .items()
            .is_empty()
    );

    let (stamps, visits) = (
        find_navigation::raw_stamps(),
        crate::app::chat_ui::report_collapse_visits(),
    );
    drop(app.handle_chat_ui(Action::Find(target, format!("{needle}Z"))));
    assert_eq!(
        find_navigation::raw_stamps() - stamps,
        1,
        "a keystroke proves Find's sources once, not again to step"
    );
    assert_eq!(
        crate::app::chat_ui::report_collapse_visits() - visits,
        1,
        "restoring visits only the report Find revealed, not every cached item"
    );
    let live = app.chat_runtime_mut(target).unwrap();
    assert!(!live.item_expanded("report-7"));
    assert!(
        live.presentation_cache()["report-7"]
            .markdown
            .items()
            .is_empty(),
        "the revealed report's parsed body is dropped again"
    );
}

/// An open report or message shows what was delivered, not the provider's
/// address for whoever sent it, and Find does not match that address.
#[test]
fn open_deliveries_show_no_sender_address() {
    const BODY: &str = "Readable delivered body with the original contents preserved.";
    const SENDER: &str = "a404930e4df62e728";
    for kind in [chat::DeliveryKind::Report, chat::DeliveryKind::Message] {
        let delivered = chat::Item {
            id: "sender-address".into(),
            role: Role::User,
            at: None,
            started_at: None,
            content: ItemContent::Delivery {
                kind,
                from: if kind == chat::DeliveryKind::Message {
                    "Fixture peer".into()
                } else {
                    String::new()
                },
                sender: SENDER.into(),
                summary: "Agent fixture finished".into(),
                body: BODY.into(),
            },
        };
        let (runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&delivered));
        let target = runtime.target;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.cards
            .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
        drop(app.handle_chat_ui(Action::Toggle(target, delivered.id.clone().into())));
        let live = app.chat_runtime_mut(target).unwrap();
        preparation::drain_fixture(live);
        assert!(live.item_expanded(&delivered.id));
        let surface = report_surface(live, &delivered.id);
        assert!(
            surface.text.iter().any(|text| text == BODY),
            "kind={kind:?}: {:?}",
            surface.text
        );
        assert_no_sender_address(&surface, SENDER);
        assert_no_body_copy_button(&surface);
        drop(find_navigation::find_for_test(
            &mut app,
            target,
            SENDER.into(),
        ));
        let live = app.chat_runtime_mut(target).unwrap();
        preparation::drain_fixture(live);
        assert!(live.find_matches.is_empty(), "kind={kind:?}");
        drop(app.handle_chat_ui(Action::CloseFind(target)));
        assert!(
            app.chat_runtime_mut(target)
                .unwrap()
                .item_expanded(&delivered.id),
            "closing Find preserves the reader's explicit disclosure"
        );
    }
}

/// A permission request sent to a reviewer reads as the chat that asks and
/// what it asks for, with the time; opened, all of it is there.
#[test]
fn a_permission_request_is_a_line_that_opens_to_the_whole_of_it() {
    let asked = chat::Item {
        id: "asked".into(),
        role: Role::User,
        at: Some(1_700_000_000_000),
        started_at: None,
        content: ItemContent::Delivery {
            kind: chat::DeliveryKind::Message,
            from: "Clean up old builds".into(),
            sender: "5f0c1a52".into(),
            summary: "Asks permission for: rm -rf ~/old-builds ~/".into(),
            body: "Free disk space by deleting old builds".into(),
        },
    };
    let (runtime, _handle) = frame_cost::live_runtime(std::slice::from_ref(&asked));
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    let drawn = |app: &mut Cagents| {
        let live = app.chat_runtime_mut(target).unwrap();
        preparation::drain_fixture(live);
        report_surface(live, &asked.id)
    };
    let surface = drawn(&mut app);
    let closed = surface.text;
    for text in ["Clean up old builds", "rm -rf ~/old-builds ~/"] {
        assert!(closed.iter().any(|drawn| drawn == text), "{closed:?}");
    }
    assert!(
        surface.accessible.iter().any(|name| name.starts_with(
            "Show delivery details: Clean up old builds: rm -rf ~/old-builds ~/ \u{b7} "
        )),
        "{:?}",
        surface.accessible
    );
    assert!(!closed.iter().any(|text| text.contains("Message from")));
    assert!(!closed.iter().any(|text| text.contains("Free disk space")));
    drop(app.handle_chat_ui(Action::Toggle(target, asked.id.clone().into())));
    let open = drawn(&mut app).text;
    for text in [
        "rm -rf ~/old-builds ~/",
        "Free disk space by deleting old builds",
        "Open Clean up old builds",
    ] {
        assert!(open.iter().any(|drawn| drawn == text), "{open:?}");
    }
}

/// A report whose provider named its sender only by an ID, with no summary,
/// is headed by the agent's name where this conversation lists the agent,
/// and otherwise as another agent's; the ID is never the heading.
#[test]
fn a_report_without_a_summary_names_its_agent_not_its_id() {
    const SENDER: &str = "a17925ac2cee519e2";
    let mut report = task_report("unsummarized", String::new(), "Done.".into());
    if let ItemContent::Delivery { sender, .. } = &mut report.content {
        *sender = SENDER.into();
    }
    let (mut runtime, handle) = frame_cost::live_runtime(std::slice::from_ref(&report));
    let surface = report_surface(&runtime, "unsummarized");
    assert!(
        surface
            .text
            .iter()
            .any(|text| text == "Report from another agent: Done."),
        "{:?}",
        surface.text
    );
    assert_no_sender_address(&surface, &SENDER[..8]);
    // The row's fingerprint, which must change once its heading does.
    let print = |runtime: &Runtime| {
        use std::hash::Hasher;
        let mut hasher = crate::fingerprint::hasher();
        let cached = runtime.cache.get("unsummarized");
        runtime.hash_turn_item(0, cached, None, &mut hasher);
        hasher.finish()
    };
    let unlisted = print(&runtime);

    let mut snapshot = runtime.snapshot.as_ref().clone();
    snapshot.generation += 1;
    let mut agent = child(SENDER, ToolStatus::Succeeded, false);
    agent.description = "Build and install the app".into();
    snapshot.subagents = vec![agent];
    handle.publish_snapshot_for_test(snapshot);
    runtime.refresh();
    let named = runtime
        .listed_agent_name(SENDER)
        .expect("the agent is listed");
    assert!(!named.contains(&SENDER[..8]), "{named}");
    assert_ne!(
        unlisted,
        print(&runtime),
        "a row that names its agent redraws once the agent is listed"
    );
    let surface = report_surface(&runtime, "unsummarized");
    assert!(
        surface
            .text
            .iter()
            .any(|text| *text == format!("Report from {named}: Done.")),
        "{:?}",
        surface.text
    );
    assert_no_sender_address(&surface, &SENDER[..8]);
    // Copy says it as the row does: by the agent's name, not its ID.
    let target = runtime.target;
    let copy = message_copy_action(&runtime, "unsummarized");
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    assert_eq!(
        clipboard_write(app.handle_chat_ui(copy)),
        format!("Report from {named}\n\nDone.")
    );
}

#[test]
fn report_async_disclosure_closes_without_resurrection_from_queued_preparation() {
    let report = task_report(
        "queued-report",
        "Agent review finished".into(),
        format!(
            "# Full report\n\n{}\n```rust\nlet ready = true;\n```",
            "body paragraph\n\n".repeat(512)
        ),
    );
    let (mut runtime, handle) = frame_cost::live_runtime(std::slice::from_ref(&report));
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.busy = true;
    handle.publish_snapshot_for_test(snapshot);
    runtime.refresh();
    let target = runtime.target;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    {
        let live = app.chat_runtime_mut(target).unwrap();
        assert!(!live.preparation.contains("queued-report"));
        assert!(
            live.presentation_cache()["queued-report"]
                .markdown
                .items()
                .is_empty()
        );
    }
    drop(app.handle_chat_ui(Action::Toggle(target, "queued-report".into())));
    {
        let live = app.chat_runtime_mut(target).unwrap();
        assert!(live.item_expanded("queued-report"));
        assert!(live.preparation.contains("queued-report"));
        let cached = &live.presentation_cache()["queued-report"];
        assert!(cached.preparing && cached.placeholder);
        assert!(
            cached.markdown.items().is_empty(),
            "opening only admits work; UI must not parse it"
        );
    }
    drop(app.handle_chat_ui(Action::Toggle(target, "queued-report".into())));
    {
        let live = app.chat_runtime_mut(target).unwrap();
        assert!(!live.item_expanded("queued-report"));
        // Complete the already admitted original job after the reader closed
        // it. The actual Ready handler must discard this now-unwanted body.
        preparation::drain_fixture(live);
        let cached = &live.presentation_cache()["queued-report"];
        assert!(cached.markdown.items().is_empty());
        assert!(cached.fences.is_empty());
        assert_eq!(cached.report_expanded, Some(false));
        assert!(!live.preparation.contains("queued-report"));
    }
    drop(app.handle_chat_ui(Action::Toggle(target, "queued-report".into())));
    let live = app.chat_runtime_mut(target).unwrap();
    preparation::drain_fixture(live);
    let cached = &live.presentation_cache()["queued-report"];
    assert!(!cached.placeholder && !cached.markdown.items().is_empty());
    assert!(!cached.fences.is_empty());
    assert_eq!(cached.report_expanded, Some(true));
    assert_eq!(
        live.item_copy_text(CopyPart::Text, &report.content),
        live.item_copy_text(
            CopyPart::Text,
            &live.active_item("queued-report").unwrap().content
        )
    );
}

#[test]
fn busy_report_ready_and_collapse_release_actual_worker_canonical_and_palette() {
    for selected_child in [false, true] {
        let report = task_report(
            "busy-report",
            "Completed delivery while another operation is working".into(),
            format!(
                "{}\n```rust\nlet actual = true;\n```",
                "Report body\n\n".repeat(512)
            ),
        );
        let (mut runtime, handle) = frame_cost::live_runtime(std::slice::from_ref(&report));
        let target = runtime.target;
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.generation += 1;
        snapshot.busy = !selected_child;
        if selected_child {
            let mut agent = child("running-report-owner", ToolStatus::Running, false);
            agent.items = vec![Arc::new(report.clone())];
            snapshot.subagents = vec![agent];
        }
        handle.publish_snapshot_for_test(snapshot);
        runtime.refresh();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.cards
            .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
        if selected_child {
            drop(app.handle_chat_ui(Action::SelectSubagent(
                target,
                Some("running-report-owner".into()),
            )));
        }
        drop(app.handle_chat_ui(Action::Toggle(target, "busy-report".into())));
        let palette = {
            let live = app.chat_runtime_mut(target).unwrap();
            preparation::drain_fixture(live);
            assert!(live.item_expanded("busy-report"));
            let cached = &live.presentation_cache()["busy-report"];
            assert!(!cached.placeholder && !cached.markdown.items().is_empty());
            let palette = cached
                .fences
                .palette(false)
                .get(Some("rust"), "let actual = true;\n")
                .unwrap()
                .watch();
            assert!(palette());
            assert!(
                !live.preparation.contains("busy-report"),
                "a finite Report Ready removes the Shared/canonical owner even while busy"
            );
            palette
        };
        drop(app.handle_chat_ui(Action::Toggle(target, "busy-report".into())));
        preparation::retirement_barrier();
        let live = app.chat_runtime_mut(target).unwrap();
        assert!(!live.item_expanded("busy-report"));
        assert!(
            live.presentation_cache()["busy-report"]
                .markdown
                .items()
                .is_empty()
        );
        assert!(live.presentation_cache()["busy-report"].fences.is_empty());
        assert!(!live.preparation.contains("busy-report"));
        assert!(
            !palette(),
            "actual shared syntax highlighting must be released"
        );
        assert_eq!(
            live.item_copy_text(CopyPart::Text, &report.content),
            live.item_copy_text(
                CopyPart::Text,
                &live.active_item("busy-report").unwrap().content
            ),
        );
        // A closed same-ID replacement remains unparsed until disclosure;
        // reopening must admit the new original, never the retired canonical.
        let replacement = task_report(
            "busy-report",
            "Replacement delivery".into(),
            "NEW_REPORT_SOURCE_AFTER_CLOSE".into(),
        );
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.generation += 1;
        if selected_child {
            snapshot.subagents[0].items = vec![Arc::new(replacement.clone())];
        } else {
            snapshot.items = vec![Arc::new(replacement.clone())];
        }
        handle.publish_snapshot_for_test(snapshot);
        live.refresh();
        assert!(
            live.presentation_cache()["busy-report"]
                .markdown
                .items()
                .is_empty()
        );
        assert!(!live.preparation.contains("busy-report"));
        drop(app.handle_chat_ui(Action::Toggle(target, "busy-report".into())));
        let live = app.chat_runtime_mut(target).unwrap();
        preparation::drain_fixture(live);
        assert!(!live.preparation.contains("busy-report"));
        assert!(
            report_surface(live, "busy-report")
                .text
                .iter()
                .any(|text| text.contains("NEW_REPORT_SOURCE_AFTER_CLOSE"))
        );
        assert_eq!(
            live.item_copy_text(
                CopyPart::Text,
                &live.active_item("busy-report").unwrap().content
            ),
            live.item_copy_text(CopyPart::Text, &replacement.content)
        );
    }
}

#[test]
fn diagnostic_preview_widget_and_catalog_share_bounded_text_but_copy_keeps_full_original() {
    use iced::advanced::widget::Operation;
    use iced::futures::StreamExt;
    let _context = text_copy::isolated_context();
    let raw = format!(
        "{}\n{}\nFULL_ORIGINAL_END",
        quota("1:30pm", "bounded-selection"),
        "raw diagnostic ".repeat(8192)
    );
    let (runtime, _handle) =
        frame_cost::live_runtime(&[provider_error("bounded-error", Provider::Claude, &raw)]);
    let target = runtime.target;
    let key = runtime.failure_ui.incidents[0].key.clone();
    assert!(runtime.selection_document().0.is_empty());
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.cards
        .insert(target.card, CardRuntime::Chat(Box::new(runtime)));
    drop(app.handle_chat_ui(Action::ToggleFailure(target, key.clone())));
    let preview_owner = {
        let live = app.chat_runtime_mut(target).unwrap();
        let preview = live.failure_preview(&key).unwrap().0.to_owned();
        assert_eq!(preview.len(), 8192);
        assert!(!preview.contains("FULL_ORIGINAL_END"));
        let (catalog, bookmark) = live.selection_document();
        assert_eq!(catalog.search_blocks().len(), 1);
        let identity = failure::diagnostic_preview_identity(&key);
        let text = catalog
            .text(identity)
            .expect("actual visible preview catalog entry");
        assert_eq!(text.as_ref(), preview);
        let weak = Arc::downgrade(&text);
        let (start, end) = catalog.endpoints().unwrap();
        assert_eq!(catalog.copy(start, end).as_deref(), Some(preview.as_str()));
        let incident = &live.failure_ui.incidents[0];
        let mut element = selection::transcript_catalogued(
            live.failure_view(incident),
            target,
            None,
            catalog,
            bookmark,
        );
        let renderer = crate::app::tests::headless_renderer();
        let (mut tree, node) = laid_out(&mut element, &renderer, iced::Size::new(480.0, 900.0));
        #[derive(Default)]
        struct PreviewNodes(Vec<(u64, String)>);
        impl Operation for PreviewNodes {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn custom(
                &mut self,
                _: Option<&iced::advanced::widget::Id>,
                _: iced::Rectangle,
                state: &mut dyn std::any::Any,
            ) {
                if let Some(prose) = state.downcast_ref::<selectable_prose::State>()
                    && let Some(logical) = &prose.logical
                {
                    self.0.push((logical.identity, prose.plain.to_string()));
                }
            }
        }
        let actual = operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            PreviewNodes::default(),
        );
        assert_eq!(actual.0, vec![(identity, preview)]);
        weak
    };
    let task = app.handle_chat_ui(Action::CopyFailure(target, key.clone()));
    let copied = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(async {
            let mut effects =
                iced::runtime::task::into_stream(task).expect("actual CopyFailure action");
            tokio::time::timeout(Duration::from_secs(1), async {
                while let Some(effect) = effects.next().await {
                    if let Some(contents) = crate::app::chat_ui::tests::clipboard_text(effect) {
                        return contents;
                    }
                }
                panic!("CopyFailure must publish complete originals");
            })
            .await
            .expect("bounded clipboard action")
        });
    assert_eq!(copied, raw);
    drop(app.handle_chat_ui(Action::ToggleFailure(target, key)));
    let live = app.chat_runtime_mut(target).unwrap();
    assert!(live.selection_document().0.is_empty());
    preparation::retirement_barrier();
    assert!(
        preview_owner.upgrade().is_none(),
        "closed preview must leave no catalog plaintext owner"
    );
}

#[test]
fn hidden_diagnostic_metadata_releases_exact_source_and_restores_disclosure_on_rehydrate() {
    let raw = format!(
        "{}\n{}",
        quota("1:30pm", "hidden-metadata"),
        "original-diagnostic ".repeat(8192)
    );
    let (mut runtime, handle) =
        frame_cost::live_runtime(&[provider_error("hidden-error", Provider::Claude, &raw)]);
    let original = runtime.snapshot.items[0].clone();
    let weak = Arc::downgrade(&original);
    let key = runtime.failure_ui.incidents[0].key.clone();
    runtime.failure_ui.expanded.edit().insert(key.clone());
    runtime.cache_failure_preview(&key);
    assert!(runtime.failure_preview(&key).is_some());
    drop(original);
    runtime.set_visible(false).unwrap();
    runtime.cool();
    runtime.stop_holding();
    preparation::retirement_barrier();
    assert!(runtime.failure_ui.incidents.is_empty());
    assert!(runtime.failure_preview(&key).is_none());
    assert!(runtime.failure_ui.expanded.contains(&key));
    // The client's publication retires the item on its own worker, which the
    // presentation barrier does not cover.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while weak.upgrade().is_some() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(
        weak.upgrade().is_none(),
        "diagnostic metadata must not retain the hidden original item"
    );
    runtime.set_visible(true).unwrap();
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.generation += 1;
    snapshot.items = vec![Arc::new(provider_error(
        "hidden-error",
        Provider::Claude,
        &raw,
    ))];
    handle.publish_snapshot_for_test(snapshot);
    runtime.refresh();
    assert_eq!(runtime.failure_ui.incidents[0].key, key);
    assert!(runtime.failure_ui.expanded.contains(&key));
    assert_eq!(runtime.failure_details(&key).as_deref(), Some(raw.as_str()));
    assert!(runtime.failure_preview(&key).is_some());
}

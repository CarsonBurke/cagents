use super::*;
use crate::app::chat_ui::tests::{live_runtime, publish_runtime};

/// A usage limit's notice carries the limit's own mark, as the status
/// line, sidebar and inspector do, in their tone only while it holds;
/// other failures keep the caution.
#[test]
fn a_usage_limit_notice_is_headed_by_the_limits_mark() {
    use crate::sidebar::AttentionState;
    assert_eq!(
        heading_mark(Some(FailureKind::AccountLimit), true, false),
        HeadingMark::State(AttentionState::Limited)
    );
    assert_eq!(AttentionState::Limited.glyph(), Some(Icon::UsageLimit));
    // Cleared, or only recorded in the transcript, it asks nothing.
    assert_eq!(
        heading_mark(Some(FailureKind::AccountLimit), false, false),
        HeadingMark::Muted(Icon::UsageLimit)
    );
    assert_eq!(
        heading_mark(Some(FailureKind::AccountLimit), true, true),
        HeadingMark::Muted(Icon::Warning)
    );
    for kind in [None, Some(FailureKind::NoAllowance)] {
        assert_eq!(
            heading_mark(kind, true, false),
            HeadingMark::Muted(Icon::Warning)
        );
    }
}

#[test]
fn a_child_usage_limit_notice_follows_its_own_report() {
    use crate::sidebar::AttentionState;
    let provider = Provider::Claude;
    let limit = "You've hit your weekly limit · resets Nov 8, 8am (America/Vancouver)";
    let (mut runtime, handle) = live_runtime(provider, Vec::new());
    let mut child = chat::Subagent {
        id: "worker".into(),
        kind: "Review".into(),
        description: "Review the checkout".into(),
        model: None,
        status: chat::ToolStatus::Running,
        waiting: false,
        detail: limit.into(),
        background: true,
        items: vec![Arc::new(provider_error(provider, "worker-limit:0", limit))],
    };
    publish_runtime(&mut runtime, &handle, |snapshot| {
        snapshot.subagents = vec![child.clone()];
    });
    assert!(!runtime.failure_ui.active_account_limit());
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    let key = runtime.failure_ui.incidents[0].key.clone();
    // The live report adds no evidence of its own, so a later publication
    // keeps a confirmed reset for this incident.
    let evidence = runtime.failure_ui.incidents[0].reset_sources.clone();
    publish_runtime(&mut runtime, &handle, |snapshot| {
        snapshot.subagents = vec![child.clone()];
    });
    assert_eq!(runtime.failure_ui.incidents[0].reset_sources, evidence);
    let muted = HeadingMark::Muted(Icon::UsageLimit);
    assert_eq!(
        runtime.timeline_notice_mark(&runtime.failure_ui.incidents[0], false),
        muted
    );
    runtime.selected_subagent = Some(child.id.clone());
    assert_eq!(
        runtime.timeline_notice_mark(&runtime.failure_ui.incidents[0], false),
        HeadingMark::State(AttentionState::Limited)
    );
    // Its words are drawn as its mark is, muted only once it is over.
    let holds = |runtime: &Runtime| runtime.notice_holds(&runtime.failure_ui.incidents[0], false);
    assert!(holds(&runtime));
    assert_eq!(
        runtime.timeline_notice_mark(&runtime.failure_ui.incidents[0], true),
        muted
    );

    child.status = chat::ToolStatus::Failed;
    publish_runtime(&mut runtime, &handle, |snapshot| {
        snapshot.subagents = vec![child.clone()];
    });
    assert_eq!(
        runtime.timeline_notice_mark(&runtime.failure_ui.incidents[0], false),
        muted
    );

    assert!(!holds(&runtime));

    child.status = chat::ToolStatus::Running;
    child.detail.clear();
    publish_runtime(&mut runtime, &handle, |snapshot| {
        snapshot.subagents = vec![child];
    });
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    assert_eq!(runtime.failure_ui.incidents[0].key, key);
    assert_eq!(
        runtime.timeline_notice_mark(&runtime.failure_ui.incidents[0], false),
        muted
    );
}

#[test]
fn siblings_with_the_same_limit_keep_independent_activity_marks() {
    use crate::sidebar::AttentionState;
    let provider = Provider::Claude;
    let limit = "You've hit your weekly limit · resets Nov 8, 8am (America/Vancouver)";
    let (mut runtime, handle) = live_runtime(
        provider,
        vec![text("prompt:0", chat::Role::User, "Review the checkout")],
    );
    publish_runtime(&mut runtime, &handle, |snapshot| {
        for (id, status) in [
            ("waiting-child", chat::ToolStatus::Running),
            ("ended-child", chat::ToolStatus::Failed),
        ] {
            let mut call = text(id, chat::Role::Assistant, "");
            call.content = ItemContent::Tool {
                name: "Agent".into(),
                input: "Review the checkout".into(),
                output: String::new(),
                status,
            };
            snapshot.items.push(Arc::new(call));
            snapshot.subagents.push(chat::Subagent {
                id: id.into(),
                kind: "Review".into(),
                description: "Review the checkout".into(),
                model: None,
                status,
                waiting: status == chat::ToolStatus::Running,
                detail: limit.into(),
                background: true,
                items: Vec::new(),
            });
        }
    });
    let incident = &runtime.failure_ui.incidents[0];
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    assert!(runtime.incident_has_child_detail(incident, "waiting-child"));
    assert!(runtime.incident_has_child_detail(incident, "ended-child"));
    assert_eq!(
        runtime.timeline_notice_mark(incident, false),
        HeadingMark::Muted(Icon::UsageLimit)
    );

    runtime.selected_subagent = Some("waiting-child".into());
    assert_eq!(
        runtime.timeline_notice_mark(incident, false),
        HeadingMark::State(AttentionState::Limited)
    );
    runtime.selected_subagent = Some("ended-child".into());
    assert_eq!(
        runtime.timeline_notice_mark(incident, false),
        HeadingMark::Muted(Icon::UsageLimit)
    );
}

/// A provider's reason stays one readable line beside the summary.
#[test]
fn a_provider_s_reason_is_one_bounded_line() {
    assert_eq!(
        reason_line("  402 Payment Required\nrequest id 7 "),
        "402 Payment Required"
    );
    let long = "x".repeat(400);
    let line = reason_line(&long);
    assert_eq!(line.chars().count(), 280);
    assert!(line.ends_with('…'));
    assert_eq!(reason_line(&"y".repeat(280)), "y".repeat(280));
}

#[test]
fn details_leave_out_the_summary_the_notice_already_shows() {
    // A report that only begins with the summary's words, or has nothing
    // beyond it, is shown whole.
    for text in [
        "Headline\nsame paragraph",
        "Headline continues",
        "Headline\n\n  ",
    ] {
        assert_eq!(beyond_summary(text, "Headline"), text);
    }
    assert_eq!(beyond_summary("Headline\n\nrest", "Headline"), "rest");
}

fn text(id: &str, role: chat::Role, body: &str) -> chat::Item {
    chat::Item {
        id: id.into(),
        role,
        at: None,
        started_at: None,
        content: ItemContent::Text {
            text: body.into(),
            thinking: false,
            phase: chat::Phase::Final,
        },
    }
}

fn image(id: &str) -> chat::Item {
    chat::Item {
        id: id.into(),
        role: chat::Role::User,
        at: None,
        started_at: None,
        content: ItemContent::Image {
            path: String::new(),
            description: "Synthetic image".into(),
            reference: None,
            steered: false,
        },
    }
}

fn provider_error(provider: Provider, id: &str, body: &str) -> chat::Item {
    let mut item = text(id, chat::Role::System, body);
    assert!(chat::failure::mark_provider_error(provider, &mut item));
    item
}

#[test]
fn a_delivery_outcome_notice_shows_its_own_next_step_once() {
    let outcome = State::metadata(
        Provider::Claude,
        chat::failure::delivery::UNACKNOWLEDGED_INPUT,
        false,
        "",
    )
    .unwrap();
    assert_eq!(outcome.summary, "Claude hasn't confirmed this yet.");
    assert_eq!(
        outcome.guidance,
        "It may still go through, so check the conversation before trying again."
    );
    // An outcome is recognised only by its whole text, so the notice's
    // summary and next step are everything its details would show: they
    // are not offered again, for Claude's own outcomes as for a refused
    // account switch.
    for text in [
        chat::failure::delivery::UNACKNOWLEDGED_INPUT,
        chat::failure::delivery::UNSETTLED_INPUT,
        chat::failure::delivery::ACCOUNT_SWITCH_BUSY,
    ] {
        let outcome = State::metadata(Provider::Claude, text, false, "").unwrap();
        assert!(outcome.explained, "{text}");
        assert_eq!(
            format!("{} {}", outcome.summary, outcome.guidance),
            text,
            "the notice shows the whole original"
        );
    }
    // A report of cagents' own workings is said plainly, and the report
    // itself stays under Details.
    let lost = State::metadata(
        Provider::Codex,
        chat::failure::COMMAND_UNACKNOWLEDGED,
        false,
        "",
    )
    .unwrap();
    assert_eq!(lost.summary, "Codex hasn't confirmed this.");
    assert_eq!(
        lost.guidance,
        "It may still go through, so check the chat before trying again."
    );
    assert!(!lost.explained);
    // The same words from the provider itself are shown as it wrote them.
    let quoted = "The native holder is gone";
    let read = |ours| State::read(Provider::Codex, quoted, false, ours, "").unwrap();
    assert_eq!(read(true).summary, "Something went wrong with this chat.");
    assert_eq!(read(false).summary, quoted);
    // Other unrecognised failures keep the general guidance and their
    // details, and a filter for known failures still drops them.
    let other = State::metadata(Provider::Claude, "Something else broke", false, "").unwrap();
    // Nothing is known about what to do, so the notice says only what
    // happened.
    assert_eq!(other.guidance, "");
    assert!(!other.explained);
    // An outcome quoted inside a longer report is not the outcome, so the
    // report keeps its details.
    let quoted = format!("Proxy said: {}", chat::failure::delivery::UNSETTLED_INPUT);
    assert!(
        !State::metadata(Provider::Claude, &quoted, false, "")
            .unwrap()
            .explained
    );
    assert!(State::metadata(Provider::Claude, "Something else broke", true, "").is_none());
}

/// The content-part ID a provider's decoder assigns to one message.
fn part(provider: Provider, message: &str, index: usize) -> String {
    match provider {
        Provider::Codex => format!("{message}/input/{index}"),
        Provider::Claude | Provider::Omp => format!("{message}:{index}"),
        Provider::Antigravity | Provider::Muse | Provider::OpenCode | Provider::Vibe => {
            unreachable!("no native chat decodes them")
        }
    }
}

fn delivery(id: &str, summary: &str) -> chat::Item {
    let mut item = text(id, chat::Role::User, "");
    item.content = ItemContent::Delivery {
        kind: chat::DeliveryKind::Notice,
        from: String::new(),
        sender: String::new(),
        summary: summary.into(),
        body: String::new(),
    };
    item
}

fn tool(id: &str) -> chat::Item {
    let mut item = text(id, chat::Role::Assistant, "");
    item.content = ItemContent::Tool {
        name: "Bash".into(),
        input: "ls".into(),
        output: String::new(),
        status: chat::ToolStatus::Succeeded,
    };
    item
}

fn publish_error(runtime: &mut Runtime, handle: &ClientHandle, error: &str) {
    publish_runtime(runtime, handle, |next| next.error = Some(error.into()));
}

/// Whether the incident's notice is part of the visible transcript.
fn notice_visible(runtime: &mut Runtime, key: &str) -> bool {
    runtime.failure_ui.expanded.edit().insert(key.to_owned());
    runtime.cache_failure_preview(key);
    runtime
        .selection_document()
        .0
        .text(diagnostic_preview_identity(key))
        .is_some()
}

/// Claude reports an API error twice: as the marked assistant message
/// and as the adapter's report of its code. The reader sees one notice,
/// titled by what the provider said rather than by its envelope or code,
/// and its details hold the original once.
#[test]
fn an_api_error_and_its_report_are_one_notice_in_the_providers_words() {
    let said = "API Error: Opus 5.5's safeguards flagged this session \
            (https://policy.example.test/usage). You may be seeing this for the first time.\n\n\
            Try rephrasing the request in a new chat or change your model.\n\n\
            Request ID: req_fixture";
    let report = chat::failure::claude_error_report("invalid_request", said);
    let (mut runtime, handle) = live_runtime(
        Provider::Claude,
        vec![
            text("prompt-1", chat::Role::User, "Fixture question"),
            provider_error(Provider::Claude, "msg_fixture:0", said),
        ],
    );
    publish_error(&mut runtime, &handle, &report);
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    let incident = &runtime.failure_ui.incidents[0];
    assert_eq!(
        incident.summary,
        "Opus 5.5's safeguards flagged this session."
    );
    let key = incident.key.clone();
    assert_eq!(
        runtime.failure_details(&key).as_deref(),
        Some(report.as_str())
    );
    runtime.failure_ui.expanded.edit().insert(key.clone());
    runtime.cache_failure_preview(&key);
    assert_eq!(
        runtime.failure_preview(&key),
        Some((report.as_str(), false))
    );
}

/// When only the report's code says what failed, the one notice says it.
#[test]
fn an_api_error_reads_as_what_its_reported_code_says() {
    let said = "API Error: Request rejected · temporary issue";
    let (mut runtime, handle) = live_runtime(
        Provider::Claude,
        vec![
            text("prompt-1", chat::Role::User, "Fixture question"),
            provider_error(Provider::Claude, "msg_fixture:0", said),
        ],
    );
    assert_eq!(runtime.failure_ui.incidents[0].kind, None);
    publish_error(
        &mut runtime,
        &handle,
        &chat::failure::claude_error_report("rate_limit", said),
    );
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    let incident = &runtime.failure_ui.incidents[0];
    assert_eq!(incident.kind, Some(FailureKind::AccountLimit));
    assert_eq!(incident.summary, "Claude usage limit reached");
}

#[test]
fn reset_evidence_rejects_a_new_rejection_without_any_usage_update() {
    let raw = "You've hit your Fable limit · resets 9pm (UTC)";
    let (mut runtime, handle) = live_runtime(
        Provider::Claude,
        vec![
            text("prompt-1", chat::Role::User, "Fixture question"),
            provider_error(Provider::Claude, "failure-1", raw),
        ],
    );
    runtime.refresh_failure_ui();
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    assert_eq!(
        runtime.failure_ui.incidents[0].kind,
        Some(FailureKind::AccountLimit)
    );
    let original_summary = runtime.failure_ui.incidents[0].summary.clone();
    let original = runtime.reset_limit_incidents();
    assert!(
        !original.0.is_empty(),
        "fixture must classify a real limit incident"
    );
    assert!(original.contains(&runtime.reset_limit_incidents()));
    publish_runtime(&mut runtime, &handle, |next| {
        next.items
            .push(Arc::new(text("prompt-2", chat::Role::User, "Continue")));
        next.items
            .push(Arc::new(provider_error(Provider::Claude, "failure-2", raw)));
    });
    assert_eq!(runtime.failure_ui.incidents.len(), 2);
    assert!(runtime.failure_ui.incidents.iter().all(|incident| {
        incident.kind == Some(FailureKind::AccountLimit) && incident.summary == original_summary
    }));
    let current = runtime.reset_limit_incidents();
    assert!(current.0.keys().any(|key| !original.0.contains_key(key)));
    assert!(
        !original.contains(&current),
        "same summary in a later turn is a new occurrence"
    );
}

#[test]
fn one_limit_response_streams_once_but_a_new_request_in_the_same_prompt_is_observed() {
    let raw = "You've hit your Fable limit · resets 9pm (UTC)";
    let (mut runtime, handle) = live_runtime(
        Provider::Claude,
        vec![
            text("prompt", chat::Role::User, "Fixture question"),
            provider_error(Provider::Claude, "response-a:0", raw),
        ],
    );
    runtime.refresh_failure_ui();
    let first = runtime.failure_ui.limit_occurrence;
    publish_runtime(&mut runtime, &handle, |next| {
        next.items.push(Arc::new(provider_error(
            Provider::Claude,
            "response-a:1",
            raw,
        )));
    });
    assert_eq!(
        runtime.failure_ui.limit_occurrence, first,
        "streamed fragments share one request"
    );
    publish_runtime(&mut runtime, &handle, |next| {
        next.items.push(Arc::new(provider_error(
            Provider::Claude,
            "response-b:0",
            raw,
        )));
    });
    assert_eq!(
        runtime.failure_ui.incidents.len(),
        1,
        "same prompt keeps one historical card"
    );
    assert_eq!(
        runtime.failure_ui.limit_occurrence,
        first + 1,
        "a new rejected request still refreshes inventory"
    );
}

#[test]
fn diagnostic_disclosure_keeps_copy_action_and_focus_when_expanded() {
    use iced::advanced::{
        Layout, layout,
        widget::{Operation, Tree, operation::Focusable},
    };
    use iced_accessibility::accesskit::Role;

    struct Focus {
        first: bool,
        controls: Vec<bool>,
    }
    impl Operation for Focus {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            _: Option<&widget::Id>,
            _: iced::Rectangle,
            state: &mut dyn Focusable,
        ) {
            if self.first && self.controls.is_empty() {
                state.focus();
            }
            self.controls.push(state.is_focused());
        }
    }

    let (mut runtime, _handle) = live_runtime(Provider::Claude, Vec::new());
    let incident = Incident {
        key: "fixture-failure".into(),
        summary: "The command failed".into(),
        guidance: "",
        kind: None,
        reason: None,
        explained: false,
        sources: Vec::new(),
        reset_sources: Default::default(),
        first_item: None,
        anchor: None,
        at: None,
        child_scope: None,
        live_limit_children: Default::default(),
        active_recovery: false,
        attempts: 1,
    };
    let renderer = crate::app::tests::headless_renderer();
    let card = |runtime: &Runtime| {
        runtime.failure_card(
            crate::ui_controls::passive_icon(Icon::Warning, design::LEADING_ICON_SIZE),
            incident.summary.clone(),
            Vec::new(),
            Vec::new(),
            Some(&incident),
        )
    };
    let mut tree = Tree::new(card(&runtime).as_widget());
    for (index, open) in [false, true, false].into_iter().enumerate() {
        if open {
            runtime
                .failure_ui
                .expanded
                .edit()
                .insert(incident.key.clone());
        } else {
            runtime.failure_ui.expanded.edit().remove(&incident.key);
        }
        let mut element = card(&runtime);
        tree.diff(element.as_widget_mut());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(240.0, 800.0)),
        );
        let layout = Layout::new(&node);
        let accessible =
            element
                .as_widget()
                .a11y_nodes(layout, &tree, iced::mouse::Cursor::Unavailable);
        let buttons = accessible
            .root()
            .iter()
            .chain(accessible.children())
            .filter(|node| node.node().role() == Role::Button)
            .collect::<Vec<_>>();
        // Copying is for details that are there to read.
        assert_eq!(buttons.len(), if open { 2 } else { 1 });
        assert_eq!(
            buttons[0].node().label(),
            Some(if open {
                "Hide technical details for The command failed"
            } else {
                "Show technical details for The command failed"
            })
        );
        if open {
            assert_eq!(
                buttons[1].node().label(),
                Some("Copy original diagnostics for The command failed")
            );
        }
        let mut focus = Focus {
            first: index == 0,
            controls: Vec::new(),
        };
        element
            .as_widget_mut()
            .operate(&mut tree, layout, &renderer, &mut focus);
        assert!(focus.controls[0]);
        assert_eq!(focus.controls.len(), buttons.len());
    }
}

#[test]
fn multipart_prompt_failure_shows_one_notice() {
    let raw = "Failed to authenticate: OAuth session expired and could not be refreshed";
    let message = "11111111-1111-4111-8111-111111111111";
    for provider in [Provider::Claude, Provider::Codex, Provider::Omp] {
        let mut items = vec![text(
            &part(provider, message, 0),
            chat::Role::User,
            "Inspect these images",
        )];
        items.extend((1..=8).map(|index| image(&part(provider, message, index))));
        let (mut runtime, handle) = live_runtime(provider, items);
        publish_error(&mut runtime, &handle, raw);

        // The retained note (first part) and the current error (scoped by
        // the last image part) must resolve to the same message.
        assert_eq!(runtime.failures.len(), 1);
        assert_eq!(
            runtime.failure_ui.incidents.len(),
            1,
            "one notice per message, not per content part: {provider:?}"
        );
        let incident = &runtime.failure_ui.incidents[0];
        assert_eq!(
            incident.anchor.as_deref(),
            Some(part(provider, message, 0).as_str()),
            "drawn after the prompt's only group"
        );
        let key = incident.key.clone();
        assert_eq!(runtime.failure_details(&key).as_deref(), Some(raw));
        // A sign-in the chat can mend is drawn with its recovery instead.
        let mends = provider == Provider::Claude;
        assert_eq!(incident.active_recovery, mends);
        assert_eq!(notice_visible(&mut runtime, &key), !mends);

        let revision = runtime.failure_ui.revision;
        runtime.refresh();
        assert_eq!(runtime.failure_ui.revision, revision);
    }
}

/// Sending again while the sign-in is still refused is one failure that
/// still holds, not a copy for each attempt (#1915), however the provider
/// words it. What each attempt reported stays under its details.
#[test]
fn attempts_that_fail_the_same_way_read_as_one_notice() {
    let provider = Provider::Claude;
    let expired = "Failed to authenticate: OAuth session expired and could not be refreshed";
    let signed_out = "Not logged in · Please run /login";
    let attempt = |index: usize, words: &str| {
        [
            text(&format!("ask-{index}:0"), chat::Role::User, "."),
            provider_error(provider, &format!("refused-{index}"), words),
        ]
    };
    let (mut runtime, handle) = live_runtime(provider, attempt(1, expired).to_vec());
    publish_error(&mut runtime, &handle, expired);
    for (index, words) in [(2, expired), (3, signed_out)] {
        publish_runtime(&mut runtime, &handle, |next| {
            next.turn_generation += 1;
            next.error = None;
            next.items.extend(attempt(index, words).map(Arc::new));
        });
        publish_error(&mut runtime, &handle, words);
    }
    let [incident] = &runtime.failure_ui.incidents[..] else {
        panic!("one notice");
    };
    assert_eq!(incident.attempts, 3);
    // The latest attempt says how the login stands.
    assert_eq!(incident.headline(), "Claude isn't signed in · 3 attempts");
    let details = runtime.failure_details(&incident.key).unwrap();
    assert!(details.contains(expired) && details.contains(signed_out));

    // The history alone, as after a restart, reads the same, and the notice
    // is drawn with the latest attempt.
    let items = [(1, expired), (2, expired), (3, signed_out)]
        .into_iter()
        .flat_map(|(index, words)| attempt(index, words))
        .collect();
    let (runtime, _) = live_runtime(provider, items);
    let [incident] = &runtime.failure_ui.incidents[..] else {
        panic!("one notice");
    };
    assert_eq!(incident.headline(), "Claude isn't signed in · 3 attempts");
    let latest = runtime.turns.last().unwrap();
    assert_eq!(runtime.placed_turn_notices(latest).len(), 1);
}

#[test]
fn work_or_another_failure_between_attempts_keeps_them_apart() {
    let provider = Provider::Claude;
    let expired = "Failed to authenticate: OAuth session expired and could not be refreshed";
    let failed = |id: &str, words: &str| provider_error(provider, id, words);
    let ask = |id: &str| text(id, chat::Role::User, "Try");
    for between in [
        vec![ask("b:0"), text("answer", chat::Role::Assistant, "Done.")],
        vec![ask("b:0"), failed("other", "API Error: 529 Overloaded")],
        vec![],
    ] {
        let apart = !between.is_empty();
        let mut items = vec![ask("a:0"), failed("first", expired)];
        items.extend(between);
        items.extend([ask("c:0"), failed("last", expired)]);
        let (runtime, _) = live_runtime(provider, items);
        let expired: Vec<_> = runtime
            .failure_ui
            .incidents
            .iter()
            .filter(|incident| incident.summary == "Claude sign-in expired")
            .map(|incident| incident.attempts)
            .collect();
        assert_eq!(expired, if apart { vec![1, 1] } else { vec![2] });
    }
}

/// The rows of `runtime`'s only exchange each notice follows, and how
/// many rows the exchange draws.
fn notice_rows(runtime: &Runtime) -> (Vec<usize>, usize) {
    assert_eq!(runtime.turns.len(), 1);
    let turn = &runtime.turns[0];
    let rows = runtime.turn_row_count(turn);
    let placed = runtime
        .placed_turn_notices(turn)
        .into_iter()
        .map(|(before, _)| before)
        .collect();
    (placed, rows)
}

/// A command the system stops while the agent works on is reported where
/// it happened: the work and the answer that follow are drawn after the
/// notice, rather than the notice trailing the exchange above the
/// composer.
#[test]
fn a_notice_mid_exchange_stays_where_it_happened() {
    let provider = Provider::Claude;
    let (mut runtime, handle) = live_runtime(
        provider,
        vec![
            text("ask:0", chat::Role::User, "Build it"),
            tool("first-tool"),
        ],
    );
    let report = format!(
        "{} systemd-oomd ended it; the agent is still running.",
        chat::failure::COMMAND_OUT_OF_MEMORY
    );
    publish_error(&mut runtime, &handle, &report);
    publish_runtime(&mut runtime, &handle, |next| {
        next.items.push(Arc::new(tool("second-tool")));
        next.items.push(Arc::new(text(
            "answer",
            chat::Role::Assistant,
            "Built it on the second try.",
        )));
    });
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    let incident = &runtime.failure_ui.incidents[0];
    assert_eq!(
        incident.anchor.as_deref(),
        Some(runtime.turns[0].key.as_str())
    );
    assert_eq!(incident.at, Some(1), "at the command that was running");
    assert_eq!(
        incident.summary,
        "A command failed because the computer ran out of memory"
    );
    // The prompt and the steps come before it; the answer after.
    assert_eq!(notice_rows(&runtime), (vec![2], 3));
}

/// The daemon records a stopped command in the transcript itself, so a
/// window that attaches after it happened, with nothing of its own to place
/// it, draws the notice where it happened, and the conversation reports no
/// error once the agent has carried on and finished.
#[test]
fn a_recorded_command_stop_is_drawn_where_it_happened_in_any_window() {
    let provider = Provider::Claude;
    let report = format!(
        "{} systemd-oomd ended it (3 processes); the agent carried on.",
        chat::failure::COMMAND_OUT_OF_MEMORY
    );
    let notice = chat::failure::command_stop_notice("stop".into(), report.clone(), Some(1));
    let (mut runtime, handle) = live_runtime(
        provider,
        vec![
            text("ask:0", chat::Role::User, "Build it"),
            tool("first-tool"),
            notice,
        ],
    );
    publish_runtime(&mut runtime, &handle, |next| {
        next.busy = false;
        next.items.push(Arc::new(tool("second-tool")));
        next.items.push(Arc::new(text(
            "answer",
            chat::Role::Assistant,
            "Built it on the second try.",
        )));
    });
    assert_eq!(runtime.reported_errors().count(), 0);
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    let incident = &runtime.failure_ui.incidents[0];
    assert_eq!(
        incident.anchor.as_deref(),
        Some(runtime.turns[0].key.as_str())
    );
    assert_eq!(incident.at, Some(2), "at its own place");
    assert_eq!(incident.kind, Some(FailureKind::CommandOutOfMemory));
    assert!(!incident.current(), "a record, not the chat's state");
    assert_eq!(
        incident.summary,
        "A command failed because the computer ran out of memory"
    );
    // One compact line: its report is behind the disclosure.
    assert!(runtime.notice_has_details(incident, &incident.summary));
    // That the agent was told stays true after the turn, so it stays shown.
    assert_eq!(
        notice_advice(incident, false),
        Some("The agent was told the command failed.")
    );
    let key = incident.key.clone();
    // It ends the work under way when it happened; the retry and the
    // answer that followed are drawn after it.
    assert_eq!(runtime.turns.len(), 2);
    let placed = |turn: &turn::Turn| -> Vec<usize> {
        runtime
            .placed_turn_notices(turn)
            .into_iter()
            .map(|(before, _)| before)
            .collect()
    };
    assert_eq!(
        placed(&runtime.turns[0]),
        [runtime.turn_row_count(&runtime.turns[0])]
    );
    assert!(placed(&runtime.turns[1]).is_empty());
    assert!(notice_visible(&mut runtime, &key));
}

/// Selecting the conversation reads a notice where it is drawn. A
/// subagent's provider failure among the steps is drawn before the strip,
/// which starts at the first step that is not a notice, so its details
/// come between the prompt and the answer, ahead of the steps.
#[test]
fn selection_reads_a_notice_where_it_is_drawn() {
    let provider = Provider::Claude;
    let (mut runtime, handle) = live_runtime(
        provider,
        vec![
            text("ask:0", chat::Role::User, "Build it"),
            // A subagent whose provider failed: a step that is drawn
            // as a notice.
            {
                let mut failed = tool("failed-agent");
                failed.content = ItemContent::Tool {
                    name: "Agent".into(),
                    input: "{}".into(),
                    output: "Agent terminated early due to an API error: You've hit your \
                                 weekly limit · resets Nov 8, 8am (America/Vancouver)"
                        .into(),
                    status: chat::ToolStatus::Failed,
                };
                failed
            },
            tool("later-tool"),
            text("answer", chat::Role::Assistant, "Built it."),
        ],
    );
    // Selection reads what is prepared to be drawn.
    runtime.show(true);
    publish_runtime(&mut runtime, &handle, |next| next.generation += 1);
    crate::app::chat_ui::preparation::drain_fixture(&mut runtime);
    let key = runtime.failure_ui.incidents[0].key.clone();
    runtime.failure_ui.expanded.edit().insert(key.clone());
    runtime.refresh_failure_previews();
    let turn = runtime.turns[0].key.clone();
    runtime.opened.edit().insert(turn, true);
    assert!(runtime.steps_shown(&runtime.turns[0]));
    // Drawn after the prompt, ahead of the strip and the answer.
    assert_eq!(notice_rows(&runtime), (vec![1], 3));

    let catalog = runtime.selection_document().0;
    let blocks = catalog.search_blocks();
    let position = |needle: &str| {
        blocks
            .iter()
            .position(|(_, text)| text.contains(needle))
            .unwrap_or_else(|| panic!("{needle} in {blocks:?}"))
    };
    let notice = catalog
        .position(diagnostic_preview_identity(&key))
        .expect("the open notice's details are selectable");
    let prompt = position("Build it");
    let answer = position("Built it.");
    assert!(prompt < notice, "{blocks:?}");
    assert!(notice < answer, "{blocks:?}");
}

/// An error the window reports itself, with no note to place it, stays
/// where the conversation ended when it was reported.
#[test]
fn a_local_error_stays_where_it_was_reported() {
    let provider = Provider::Claude;
    let (mut runtime, handle) = live_runtime(
        provider,
        vec![
            text("ask:0", chat::Role::User, "First"),
            text("reply", chat::Role::Assistant, "Done."),
        ],
    );
    let error = "The exact agent session is no longer attached";
    runtime.error = Some(error.into());
    runtime.refresh_failure_ui();
    let first = runtime.turns[0].key.clone();
    publish_runtime(&mut runtime, &handle, |next| {
        next.items
            .push(Arc::new(text("ask-2:0", chat::Role::User, "Again")));
        next.items.push(Arc::new(text(
            "reply-2",
            chat::Role::Assistant,
            "Done again.",
        )));
    });
    assert_eq!(runtime.error.as_deref(), Some(error));
    assert_eq!(runtime.turns.len(), 2);
    let incident = &runtime.failure_ui.incidents[0];
    assert_eq!(incident.summary, error);
    // Nothing is known of what to do, so the notice says only what
    // happened.
    assert_eq!(incident.guidance, "");
    assert_eq!(incident.anchor.as_deref(), Some(first.as_str()));
    assert_eq!(incident.at, Some(1));
}

/// One reported while an earlier page is shown has no place on that page. It
/// takes the end of the conversation once that is back, and keeps it.
#[test]
fn a_local_error_seen_over_an_earlier_page_is_placed_once_the_latest_is_back() {
    let (mut runtime, handle) = live_runtime(
        Provider::Claude,
        vec![
            text("ask:0", chat::Role::User, "First"),
            text("reply", chat::Role::Assistant, "Done."),
        ],
    );
    publish_runtime(&mut runtime, &handle, |page| page.has_later = true);
    runtime.error = Some("The exact agent session is no longer attached".into());
    runtime.refresh_failure_ui();
    publish_runtime(&mut runtime, &handle, |page| page.has_later = false);
    let first = runtime.turns[0].key.clone();
    publish_runtime(&mut runtime, &handle, |next| {
        next.items
            .push(Arc::new(text("ask-2:0", chat::Role::User, "Again")));
    });
    assert_eq!(runtime.turns.len(), 2);
    let incident = &runtime.failure_ui.incidents[0];
    assert_eq!(incident.anchor.as_deref(), Some(first.as_str()));
    assert_eq!(incident.at, Some(1));
}

#[test]
fn notice_stays_below_a_reply_that_spans_several_groups() {
    let provider = Provider::Claude;
    let message = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
    let (mut runtime, handle) = live_runtime(
        provider,
        vec![
            text(&part(provider, message, 0), chat::Role::User, "Inspect"),
            image(&part(provider, message, 1)),
            text("reply-prose", chat::Role::Assistant, "Checking the images."),
            tool("reply-tool"),
        ],
    );
    assert_eq!(
        runtime.turns.len(),
        2,
        "a tool after narration opens a group"
    );
    publish_error(&mut runtime, &handle, "Opaque provider failure");
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    assert_eq!(
        runtime.failure_ui.incidents[0].anchor.as_deref(),
        Some("reply-tool")
    );

    // A later exchange does not pull the retained notice into itself.
    publish_runtime(&mut runtime, &handle, |next| {
        next.error = None;
        next.items
            .push(Arc::new(text("next-message:0", chat::Role::User, "Next")));
    });
    assert_eq!(
        runtime.failure_ui.incidents[0].anchor.as_deref(),
        Some("reply-tool")
    );
}

#[test]
fn notice_follows_work_that_a_delivery_started_after_the_prompt() {
    let provider = Provider::Claude;
    let message = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
    let (mut runtime, handle) = live_runtime(
        provider,
        vec![
            text(&part(provider, message, 0), chat::Role::User, "Inspect"),
            image(&part(provider, message, 1)),
            text(
                "reply",
                chat::Role::Assistant,
                "Started a background check.",
            ),
            delivery("finished", "Background command completed"),
            tool("followup-tool"),
            text("followup", chat::Role::Assistant, "Reviewing its output."),
        ],
    );
    assert_eq!(
        runtime.turns.last().map(|turn| turn.key.as_str()),
        Some("finished"),
        "the delivery opens the group of the work it prompted"
    );
    let raw = "Opaque provider failure";
    publish_error(&mut runtime, &handle, raw);
    assert_eq!(
        runtime.failures[0].message.as_deref(),
        Some(part(provider, message, 0).as_str()),
        "a delivery is not the reader's prompt"
    );
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    assert_eq!(
        runtime.failure_ui.incidents[0].anchor.as_deref(),
        Some("finished"),
        "below the delivery's work, where the reader is"
    );

    // The same failure recurring after more delivered work stays one
    // notice and moves below that work.
    publish_runtime(&mut runtime, &handle, |next| {
        next.error = None;
        next.items.extend([
            Arc::new(delivery("finished-again", "Background command completed")),
            Arc::new(text("more", chat::Role::Assistant, "Checking again.")),
        ]);
    });
    publish_error(&mut runtime, &handle, raw);
    assert_eq!(runtime.failures.len(), 1);
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    assert_eq!(
        runtime.failure_ui.incidents[0].anchor.as_deref(),
        Some("finished-again")
    );

    // The reader's next prompt does not take the notice with it.
    publish_runtime(&mut runtime, &handle, |next| {
        next.error = None;
        next.items
            .push(Arc::new(text("next-message:0", chat::Role::User, "Next")));
    });
    assert_eq!(
        runtime.failure_ui.incidents[0].anchor.as_deref(),
        Some("finished-again")
    );
}

/// A prompt, its reply, and work a background command's completion
/// started, as a Claude transcript carries them.
fn delivered_work(provider: Provider, message: &str) -> Vec<chat::Item> {
    vec![
        text(
            &part(provider, message, 0),
            chat::Role::User,
            "Run the tests",
        ),
        text(
            "reply",
            chat::Role::Assistant,
            "Started them in the background.",
        ),
        delivery("finished", "Background command completed"),
        tool("followup-tool"),
        text("followup", chat::Role::Assistant, "Reviewing their output."),
    ]
}

#[test]
fn notice_keeps_its_identity_and_place_after_its_prompt_pages_out() {
    let provider = Provider::Claude;
    let message = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";
    let raw = "Opaque provider failure";
    let (mut runtime, handle) = live_runtime(provider, delivered_work(provider, message));
    publish_error(&mut runtime, &handle, raw);
    let key = runtime.failure_ui.incidents[0].key.clone();
    runtime.failure_ui.expanded.edit().insert(key.clone());

    // The latest page now starts at the delivery, the error still live.
    publish_runtime(&mut runtime, &handle, |page| {
        page.has_earlier = true;
        page.items.drain(..2);
    });
    assert_eq!(
        runtime.failure_ui.incidents.len(),
        1,
        "the live error joins its note"
    );
    let incident = &runtime.failure_ui.incidents[0];
    assert_eq!(incident.key, key);
    assert!(incident.sources.contains(&Source::Snapshot));
    assert_eq!(incident.anchor.as_deref(), Some("finished"));
    assert!(runtime.failure_ui.expanded.contains(&key));
    assert!(notice_visible(&mut runtime, &key));
}

#[test]
fn a_failure_while_an_earlier_page_is_shown_is_recorded_on_the_latest_page() {
    let provider = Provider::Claude;
    let older = "12121212-1212-4212-8212-121212121212";
    let latest = "34343434-3434-4434-8434-343434343434";
    let raw = "Opaque provider failure";
    let mut items = vec![
        text(&part(provider, older, 0), chat::Role::User, "Earlier"),
        text("older-reply", chat::Role::Assistant, "Done."),
    ];
    items.extend(delivered_work(provider, latest));
    let (mut runtime, handle) = live_runtime(provider, items.clone());

    // The reader pages back to the older exchange; the failure arrives.
    publish_runtime(&mut runtime, &handle, |page| {
        page.has_later = true;
        page.items.truncate(2);
        page.error = Some(raw.into());
    });
    assert!(
        runtime.failures.is_empty(),
        "not attributed to the older prompt"
    );
    let key = runtime.failure_ui.incidents[0].key.clone();
    assert!(
        notice_visible(&mut runtime, &key),
        "the live error stays visible"
    );

    // Back on the latest page, it belongs to the latest prompt and is
    // drawn after the latest work.
    publish_runtime(&mut runtime, &handle, |page| {
        page.has_later = false;
        page.items = items.into_iter().map(Arc::new).collect();
    });
    assert_eq!(runtime.failures.len(), 1);
    assert_eq!(
        runtime.failures[0].message.as_deref(),
        Some(part(provider, latest, 0).as_str())
    );
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    let incident = &runtime.failure_ui.incidents[0];
    assert!(incident.sources.contains(&Source::Snapshot));
    assert_eq!(incident.anchor.as_deref(), Some("finished"));
    let key = incident.key.clone();
    assert!(notice_visible(&mut runtime, &key));
}

#[test]
fn a_cause_recurring_with_new_wording_is_drawn_after_its_newest_work() {
    let provider = Provider::Claude;
    let message = "abababab-abab-4bab-8bab-abababababab";
    let first = "You've hit your limit · resets 1:30pm (America/Los_Angeles)\nrequest-id: first";
    let second =
        "API Error: rate_limit_error; resets at 1:30pm (America/Los_Angeles)\nrequest-id: second";
    let (mut runtime, handle) = live_runtime(provider, delivered_work(provider, message));
    publish_error(&mut runtime, &handle, first);
    publish_runtime(&mut runtime, &handle, |next| {
        next.error = None;
        next.items.extend([
            Arc::new(delivery("finished-again", "Background command completed")),
            Arc::new(text("more", chat::Role::Assistant, "Checking again.")),
        ]);
    });
    publish_error(&mut runtime, &handle, second);
    assert_eq!(runtime.failures.len(), 2);
    assert_eq!(runtime.failure_ui.incidents.len(), 1, "one account limit");
    assert_eq!(
        runtime.failure_ui.incidents[0].anchor.as_deref(),
        Some("finished-again")
    );

    // The first wording recurring after still more work moves there too.
    publish_runtime(&mut runtime, &handle, |next| {
        next.error = None;
        next.items.extend([
            Arc::new(delivery("finished-third", "Background command completed")),
            Arc::new(text("still-more", chat::Role::Assistant, "Once more.")),
        ]);
    });
    publish_error(&mut runtime, &handle, first);
    assert_eq!(runtime.failures.len(), 2);
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    assert_eq!(
        runtime.failure_ui.incidents[0].anchor.as_deref(),
        Some("finished-third")
    );
}

#[test]
fn paged_out_first_part_keeps_the_notice_beside_the_remaining_part() {
    let provider = Provider::Claude;
    let message = "22222222-2222-4222-8222-222222222222";
    let first = part(provider, message, 0);
    let last = part(provider, message, 8);
    let raw = "Opaque provider failure\nexact original details";
    let (mut runtime, handle) = live_runtime(
        provider,
        vec![text(&first, chat::Role::User, "Prompt"), image(&last)],
    );
    publish_error(&mut runtime, &handle, raw);
    let key = runtime.failure_ui.incidents[0].key.clone();

    publish_runtime(&mut runtime, &handle, |page| {
        page.has_earlier = true;
        page.items.retain(|item| item.id == last);
    });
    assert_eq!(runtime.failures[0].message.as_deref(), Some(first.as_str()));
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    assert_eq!(runtime.failure_ui.incidents[0].key, key);
    assert_eq!(
        runtime.failure_ui.incidents[0].anchor.as_deref(),
        Some(last.as_str())
    );
    assert!(notice_visible(&mut runtime, &key));

    // An unrelated prompt must not adopt the notice of an absent message.
    publish_runtime(&mut runtime, &handle, |next| {
        next.error = None;
        next.items = vec![Arc::new(text(
            "another-message:0",
            chat::Role::User,
            "Unrelated",
        ))];
    });
    let key = runtime.failure_ui.incidents[0].key.clone();
    assert!(!notice_visible(&mut runtime, &key));
}

#[test]
fn distinct_messages_and_children_keep_identical_errors_separate() {
    let provider = Provider::Claude;
    let raw = "Opaque provider failure\nidentical complete details";
    let a = "33333333-3333-4333-8333-333333333333";
    let b = "44444444-4444-4444-8444-444444444444";
    let (mut runtime, handle) = live_runtime(
        provider,
        vec![
            text(&part(provider, a, 0), chat::Role::User, "First"),
            image(&part(provider, a, 1)),
            provider_error(provider, "error-a:0", raw),
            text(&part(provider, b, 0), chat::Role::User, "Second"),
            image(&part(provider, b, 1)),
            provider_error(provider, "error-b:0", raw),
        ],
    );
    publish_error(&mut runtime, &handle, raw);
    let [parent] = &runtime.failure_ui.incidents[..] else {
        panic!("two attempts at one failure");
    };
    assert_eq!(parent.attempts, 2);

    // Child failures reporting the same body after the multipart prompt
    // stay scoped to each child rather than merging into the parent. Starting
    // them was work, so the second message's failure is its own again.
    publish_runtime(&mut runtime, &handle, |next| {
        for id in ["child-a", "child-b"] {
            let mut call = text(id, chat::Role::Assistant, "");
            call.content = ItemContent::Tool {
                name: "Agent".into(),
                input: "Synthetic reviewer".into(),
                output: String::new(),
                status: chat::ToolStatus::Failed,
            };
            next.items.push(Arc::new(call));
        }
        next.subagents = ["child-a", "child-b"]
            .map(|id| chat::Subagent {
                id: id.into(),
                kind: "reviewer".into(),
                description: "Synthetic child failure".into(),
                model: None,
                status: chat::ToolStatus::Failed,
                waiting: false,
                detail: raw.into(),
                background: true,
                items: vec![Arc::new(provider_error(provider, "child-error:0", raw))],
            })
            .into();
    });
    let incidents = &runtime.failure_ui.incidents;
    assert_eq!(incidents.len(), 4);
    assert_eq!(
        incidents
            .iter()
            .map(|incident| &incident.key)
            .collect::<HashSet<_>>()
            .len(),
        4
    );
    for id in ["child-a", "child-b"] {
        let scoped: Vec<_> = incidents
            .iter()
            .filter(|incident| incident.child_scope.as_deref() == Some(id))
            .collect();
        assert_eq!(scoped.len(), 1);
        assert_eq!(
            scoped[0].sources,
            vec![
                Source::ChildItem(id.into(), "child-error:0".into()),
                Source::ChildDetail(id.into()),
            ]
        );
    }
}

/// #3818: a subagent the person declined to start ended on their answer,
/// not on a failure, so its reason raises no failure card.
#[test]
fn a_denied_child_raises_no_failure_card() {
    for provider in [Provider::Claude, Provider::Codex] {
        let (mut runtime, handle) = live_runtime(provider, Vec::new());
        publish_runtime(&mut runtime, &handle, |next| {
            next.subagents = vec![chat::Subagent {
                id: "child".into(),
                kind: "general-purpose".into(),
                description: "Rewrite the parser".into(),
                model: None,
                status: chat::ToolStatus::Denied,
                waiting: false,
                detail: "The user doesn't want to proceed with this tool use.".into(),
                background: false,
                items: Vec::new(),
            }];
        });
        assert!(
            runtime.failure_ui.incidents.is_empty(),
            "{provider:?}: {:?}",
            runtime
                .failure_ui
                .incidents
                .iter()
                .map(|incident| &incident.summary)
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn a_bare_failed_status_joins_the_child_error_that_is_still_its_last_item() {
    let provider = Provider::Codex;
    let raw = "You've hit your session limit · resets 3:40pm\nrequest-id: child";
    let child = |items: Vec<chat::Item>| chat::Subagent {
        id: "child".into(),
        kind: "Quinn".into(),
        description: String::new(),
        model: None,
        status: chat::ToolStatus::Failed,
        waiting: false,
        detail: "Turn failed".into(),
        background: true,
        items: items.into_iter().map(Arc::new).collect(),
    };
    let (mut runtime, handle) = live_runtime(provider, Vec::new());
    publish_runtime(&mut runtime, &handle, |next| {
        next.subagents = vec![child(vec![
            text("work", chat::Role::Assistant, "Original child work"),
            provider_error(provider, "codex-notice:limit", raw),
        ])];
    });
    let [incident] = runtime.failure_ui.incidents.as_slice() else {
        panic!("one failure is one card");
    };
    assert_eq!(
        incident.sources,
        vec![
            Source::ChildItem("child".into(), "codex-notice:limit".into()),
            Source::ChildDetail("child".into()),
        ]
    );
    // The status restates the error, so details and Copy hold the error.
    let key = incident.key.clone();
    assert_eq!(runtime.failure_details(&key).as_deref(), Some(raw));
    runtime.cache_failure_preview(&key);
    assert_eq!(runtime.failure_preview(&key), Some((raw, false)));
    let plan = runtime.failure_copy_plan(&key).unwrap().unwrap();
    assert!(
        plan.parts
            .iter()
            .all(|(source, _, _)| !matches!(source, Source::ChildDetail(_)))
    );
    // A failed read of that plan still reports on the shown card.
    assert!(runtime.failure_plan_still_shown(&key, &plan));

    // Later work means the status may describe something else, so the
    // bare status keeps its own notice rather than borrowing that cause.
    publish_runtime(&mut runtime, &handle, |next| {
        next.subagents = vec![child(vec![
            provider_error(provider, "codex-notice:limit", raw),
            text("later", chat::Role::Assistant, "Later child work"),
        ])];
    });
    assert_eq!(runtime.failure_ui.incidents.len(), 2);
}

/// A call that fails is a step of its turn, which goes on: an agent call
/// Claude refuses, as it does past its limit of agents running at once,
/// is shown failed where it was made, not as the turn failing after the
/// answer that followed it.
#[test]
fn a_failed_agent_call_the_turn_carried_on_from_is_not_a_failed_turn() {
    for provider in [Provider::Claude, Provider::Codex] {
        let message = "66666666-6666-4666-8666-666666666666";
        let mut call = text("agent-refused", chat::Role::Assistant, "");
        call.content = ItemContent::Tool {
            name: match provider {
                Provider::Codex => "spawnAgent",
                _ => "Agent",
            }
            .into(),
            input: "Review the change".into(),
            output: "Concurrent subagent limit reached. You can run 20 subagents at once. \
                         Do not retry. If the user wants more concurrent subagents, ask them to \
                         increase CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS."
                .into(),
            status: chat::ToolStatus::Failed,
        };
        let (mut runtime, handle) = live_runtime(
            provider,
            vec![
                text(&part(provider, message, 0), chat::Role::User, "Review it"),
                call.clone(),
                text(
                    "answer",
                    chat::Role::Assistant,
                    "I reviewed it myself instead.",
                ),
            ],
        );
        // The call can also have an agent listed as failed with the same
        // words, as a session kept from an older version does.
        let ItemContent::Tool { output, .. } = &call.content else {
            unreachable!()
        };
        let detail = output.clone();
        publish_runtime(&mut runtime, &handle, |next| {
            next.subagents = vec![chat::Subagent {
                id: "agent-refused".into(),
                kind: String::new(),
                description: String::new(),
                model: None,
                status: chat::ToolStatus::Failed,
                waiting: false,
                detail,
                background: false,
                items: Vec::new(),
            }];
        });
        assert!(
            runtime
                .failure_ui
                .incidents
                .iter()
                .all(|incident| incident.child_scope.is_some()),
            "{provider:?}: {:?}",
            runtime
                .failure_ui
                .incidents
                .iter()
                .map(|incident| &incident.summary)
                .collect::<Vec<_>>()
        );
        assert!(
            !diagnostic_item(provider, &call),
            "{provider:?}: drawn as its step"
        );
    }
}

/// Claude reports one weekly limit three ways when a foreground subagent
/// hits it: the failed Agent call's result, the parent's own error reply,
/// and the turn's error. The reader sees one notice with the reset time,
/// and the subagent's own transcript keeps its one notice. A background
/// subagent's call has already returned, so its failure stays with the
/// subagent until the parent itself fails.
#[test]
fn a_subagent_hitting_the_weekly_limit_shows_one_notice_with_the_reset() {
    let provider = Provider::Claude;
    let limit = "You've hit your weekly limit · resets Nov 8, 8am (America/Vancouver)";
    let terminated = format!(
        "Agent terminated early due to an API error: {limit} (error type rate_limit, \
             HTTP 429, request id req_synthetic, model sent to the API: claude-opus-5-5)"
    );
    let summary = "Claude weekly limit reached · resets Nov 8, 8am (America/Vancouver)";
    let message = "55555555-5555-4555-8555-555555555555";
    for background in [false, true] {
        let call = |status| {
            let mut call = text("agent-explore", chat::Role::Assistant, "");
            call.content = ItemContent::Tool {
                name: "Agent".into(),
                input: "How accounts store credentials".into(),
                output: match status {
                    chat::ToolStatus::Failed => terminated.clone(),
                    chat::ToolStatus::Succeeded => "Async agent launched successfully.".into(),
                    _ => String::new(),
                },
                status,
            };
            call
        };
        let child = |status, detail: &str, items: Vec<chat::Item>| chat::Subagent {
            id: "agent-explore".into(),
            kind: "Explore".into(),
            description: "How accounts store credentials".into(),
            model: None,
            status,
            waiting: false,
            detail: detail.into(),
            background,
            items: items.into_iter().map(Arc::new).collect(),
        };
        // Each transcript, the parent's and the subagent's, shows the limit
        // at most once, and the parent's is drawn in the conversation.
        let assert_notices = |runtime: &mut Runtime, stage: &str, parent: bool, child: bool| {
            let stage = format!("{stage} (background: {background})");
            let incidents = &runtime.failure_ui.incidents;
            for incident in incidents {
                assert_eq!(incident.summary, summary, "{stage}");
                assert_eq!(incident.kind, Some(FailureKind::AccountLimit), "{stage}");
            }
            let count = |scope: Option<&str>| {
                incidents
                    .iter()
                    .filter(|incident| incident.child_scope.as_deref() == scope)
                    .count()
            };
            assert_eq!(count(None), usize::from(parent), "{stage}: parent notices");
            assert_eq!(
                count(Some("agent-explore")),
                usize::from(child),
                "{stage}: subagent notices"
            );
            assert_eq!(
                incidents.len(),
                usize::from(parent) + usize::from(child),
                "{stage}"
            );
            if let Some(key) = incidents
                .iter()
                .find(|incident| incident.child_scope.is_none())
                .map(|incident| incident.key.clone())
            {
                assert!(notice_visible(runtime, &key), "{stage}");
            }
        };

        let (mut runtime, handle) = live_runtime(
            provider,
            vec![
                text(&part(provider, message, 0), chat::Role::User, "Find it"),
                call(if background {
                    chat::ToolStatus::Succeeded
                } else {
                    chat::ToolStatus::Running
                }),
            ],
        );
        assert!(runtime.failure_ui.incidents.is_empty());

        // The subagent's own error arrives while its call is still running.
        publish_runtime(&mut runtime, &handle, |next| {
            next.subagents = vec![child(
                chat::ToolStatus::Running,
                "",
                vec![provider_error(provider, "child-limit:0", limit)],
            )];
        });
        assert_notices(&mut runtime, "child error", false, true);

        // A foreground call fails with Claude's wrapper around the same
        // limit; a background subagent's failure reaches only its record.
        publish_runtime(&mut runtime, &handle, |next| {
            if !background {
                next.items[1] = Arc::new(call(chat::ToolStatus::Failed));
            }
            next.subagents = vec![child(
                chat::ToolStatus::Failed,
                &terminated,
                vec![provider_error(provider, "child-limit:0", limit)],
            )];
        });
        assert_notices(&mut runtime, "failed subagent", !background, true);

        // The parent then replies with the bare limit and the turn fails.
        publish_runtime(&mut runtime, &handle, |next| {
            next.items
                .push(Arc::new(provider_error(provider, "parent-limit:0", limit)));
        });
        assert_notices(&mut runtime, "parent error", true, true);
        publish_error(&mut runtime, &handle, limit);
        assert_notices(&mut runtime, "turn error", true, true);

        // A status reporting the limit after later child work is a new report,
        // not the earlier error, so it does not join that error's notice.
        if background {
            publish_runtime(&mut runtime, &handle, |next| {
                next.subagents = vec![child(
                    chat::ToolStatus::Failed,
                    &terminated,
                    vec![
                        provider_error(provider, "child-limit:0", limit),
                        text("resumed", chat::Role::Assistant, "Resumed child work"),
                    ],
                )];
            });
            let joined = runtime.failure_ui.incidents.iter().any(|incident| {
                incident.sources.contains(&Source::ChildItem(
                    "agent-explore".into(),
                    "child-limit:0".into(),
                )) && incident
                    .sources
                    .contains(&Source::ChildDetail("agent-explore".into()))
            });
            assert!(!joined, "a later status does not join an earlier error");
        }

        // Reopening the parent's history keeps its single notice.
        let snapshot = handle.snapshot();
        let (mut restored, _) = live_runtime(
            provider,
            snapshot.items.iter().map(|item| (**item).clone()).collect(),
        );
        assert_notices(&mut restored, "history", true, false);
    }
}

#[test]
fn opaque_item_id_does_not_alias_a_message_with_the_same_spelling() {
    let provider = Provider::Claude;
    let raw = "Opaque provider failure";
    let (runtime, _) = live_runtime(
        provider,
        vec![
            text("m", chat::Role::User, "Legacy opaque item"),
            provider_error(provider, "error-legacy:0", raw),
            text("m:0", chat::Role::User, "Canonical message"),
            provider_error(provider, "error-message:0", raw),
        ],
    );
    let [incident] = &runtime.failure_ui.incidents[..] else {
        panic!("two attempts at one failure");
    };
    assert_eq!(incident.attempts, 2, "each message is an attempt");
}

#[test]
fn error_is_attributed_to_the_incoming_message_within_a_shared_turn() {
    let raw = "Opaque provider failure\nexact original diagnostic";
    let a = "77777777-7777-4777-8777-777777777777";
    let b = "88888888-8888-4888-8888-888888888888";
    let c = "99999999-9999-4999-8999-999999999999";
    for provider in [Provider::Claude, Provider::Codex, Provider::Omp] {
        // One publication carries both adjacent prompts and the failure.
        let (mut runtime, handle) = live_runtime(provider, vec![]);
        publish_runtime(&mut runtime, &handle, |next| {
            next.items = vec![
                Arc::new(text(&part(provider, a, 0), chat::Role::User, "First")),
                Arc::new(image(&part(provider, a, 1))),
                Arc::new(text(&part(provider, b, 0), chat::Role::User, "Second")),
                Arc::new(image(&part(provider, b, 1))),
            ];
            next.error = Some(raw.into());
        });
        assert_eq!(runtime.turns.len(), 1, "adjacent prompts share a turn");
        assert_eq!(
            runtime.failures[0].message.as_deref(),
            Some(part(provider, b, 0).as_str())
        );
        assert_eq!(runtime.failure_ui.incidents.len(), 1, "{provider:?}");
        let incident = &runtime.failure_ui.incidents[0];
        assert!(incident.sources.contains(&Source::Note(0)));
        assert!(incident.sources.contains(&Source::Snapshot));
        assert_eq!(
            incident.anchor.as_deref(),
            Some(runtime.turns[0].key.as_str())
        );

        // A later message reporting the same diagnostic is another attempt.
        publish_runtime(&mut runtime, &handle, |next| {
            next.error = None;
            next.items.push(Arc::new(text(
                &part(provider, c, 0),
                chat::Role::User,
                "Third",
            )));
            next.items.push(Arc::new(image(&part(provider, c, 1))));
        });
        publish_error(&mut runtime, &handle, raw);
        assert_eq!(runtime.failures.len(), 2);
        let [incident] = &runtime.failure_ui.incidents[..] else {
            panic!("one failure that still holds: {provider:?}");
        };
        assert_eq!(incident.attempts, 2);
        for source in [Source::Note(0), Source::Note(1), Source::Snapshot] {
            assert!(incident.sources.contains(&source));
        }
    }
}

#[test]
fn opaque_note_follows_its_visible_item_and_never_borrows_another() {
    let raw = "Opaque provider failure\ncomplete original diagnostic";
    for provider in [Provider::Claude, Provider::Codex, Provider::Omp] {
        let (mut runtime, handle) = live_runtime(
            provider,
            vec![
                text("legacy-first", chat::Role::User, "First"),
                text("legacy-second", chat::Role::User, "Second"),
            ],
        );
        publish_error(&mut runtime, &handle, raw);
        // The note belongs to the later item but displays on the turn
        // that contains it, keyed by the first item.
        assert_eq!(
            runtime.failures[0].message.as_deref(),
            Some("legacy-second")
        );
        assert_eq!(
            runtime.failure_ui.incidents[0].anchor.as_deref(),
            Some("legacy-first")
        );
        let key = runtime.failure_ui.incidents[0].key.clone();
        assert!(notice_visible(&mut runtime, &key));

        publish_runtime(&mut runtime, &handle, |next| next.error = None);
        assert!(
            notice_visible(&mut runtime, &key),
            "clearing the error keeps the retained note"
        );

        // Without its group or item there is no proof of where the
        // note belongs.
        publish_runtime(&mut runtime, &handle, |next| {
            next.items = vec![Arc::new(text("legacy-third", chat::Role::User, "Third"))];
        });
        assert!(!notice_visible(&mut runtime, &key), "{provider:?}");
    }
}

#[test]
fn auth_recovery_after_paging_clears_only_the_current_message_warning() {
    let provider = Provider::Codex;
    let a = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let b = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let raw = "Authentication required. Please sign in again.";
    let (mut runtime, handle) = live_runtime(
        provider,
        vec![
            text(&part(provider, a, 0), chat::Role::User, "First"),
            image(&part(provider, a, 1)),
        ],
    );
    publish_error(&mut runtime, &handle, raw);
    let first_note = runtime.failures[0].clone();

    // A changed error in B's later group must not replace A's retained warning.
    publish_runtime(&mut runtime, &handle, |next| {
        next.items.push(Arc::new(text(
            &part(provider, b, 0),
            chat::Role::User,
            "Second",
        )));
        next.items.push(Arc::new(image(&part(provider, b, 1))));
        next.error = Some(chat::sign_in_verification_failure(
            raw,
            "Synthetic verification failure",
        ));
    });
    assert_eq!(runtime.turns.len(), 2);
    assert_eq!(runtime.failures.len(), 2);
    assert_eq!(runtime.failures[0], first_note);
    let active = |runtime: &Runtime, index: usize| {
        let note = &runtime.failures[index];
        runtime.active_auth_notice(&note.message, &note.text)
    };
    assert!(!active(&runtime, 0));
    assert!(active(&runtime, 1));

    // Paging B's first part away keeps B's scope for dedup and recovery.
    publish_runtime(&mut runtime, &handle, |page| {
        page.has_earlier = true;
        page.items.retain(|item| item.id == part(provider, b, 1));
    });
    assert!(active(&runtime, 1));
    runtime.note(runtime.failures[1].text.clone());
    assert_eq!(runtime.failures.len(), 2);

    publish_runtime(&mut runtime, &handle, |next| {
        next.error = None;
        next.busy = false;
    });
    assert_eq!(runtime.failures, vec![first_note]);
}

#[test]
fn single_line_notice_matching_raw_diagnostic_is_not_expandable() {
    use iced::advanced::{Layout, layout, widget::Tree};
    use iced_accessibility::accesskit::Role;

    let renderer = crate::app::tests::headless_renderer();
    let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(480.0, 800.0));

    let button_labels = |runtime: &Runtime, incident: &Incident| -> Vec<String> {
        let mut element = runtime.failure_view(incident);
        let mut tree = Tree::new(element.as_widget());
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let accessible = element.as_widget().a11y_nodes(
            Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        accessible
            .root()
            .iter()
            .chain(accessible.children())
            .filter(|node| node.node().role() == Role::Button)
            .filter_map(|node| node.node().label().map(str::to_owned))
            .collect()
    };

    // Plain single-line uncategorized error (even with both Note and Local
    // sources repeating the identical text) has nothing beyond its inline
    // summary, so it shows no expand toggle and no redundant Copy details.
    let plain = "No newer cached transcript is available";
    let (mut runtime, _handle) = live_runtime(
        Provider::Claude,
        vec![text("prompt-1", chat::Role::User, "Hello")],
    );
    runtime.note(plain.into());
    runtime.error = Some(plain.into());
    runtime.refresh_failure_ui();
    assert_eq!(runtime.failure_ui.incidents.len(), 1);
    let key = runtime.failure_ui.incidents[0].key.clone();
    assert!(!runtime.notice_has_details(&runtime.failure_ui.incidents[0], plain));
    assert!(button_labels(&runtime, &runtime.failure_ui.incidents[0]).is_empty());
    // Even if expanded state somehow contains the key, no redundant drawer renders.
    runtime.failure_ui.expanded.edit().insert(key.clone());
    runtime.cache_failure_preview(&key);
    assert!(button_labels(&runtime, &runtime.failure_ui.incidents[0]).is_empty());

    // Notices with distinct raw diagnostics remain expandable and offer
    // Copy details when opened.
    let cases = [
        "First line failed\nSecond line with trace id req_123".to_owned(),
        "API Error: 500 Upstream gateway timed out".to_owned(),
        "x".repeat(200),
        r#"{"error":"structured_failure"}"#.to_owned(),
    ];
    for raw in cases {
        let (mut runtime, handle) = live_runtime(
            Provider::Claude,
            vec![text("prompt-1", chat::Role::User, "Hello")],
        );
        publish_error(&mut runtime, &handle, &raw);
        assert_eq!(runtime.failure_ui.incidents.len(), 1);
        let incident = &runtime.failure_ui.incidents[0];
        let key = incident.key.clone();
        let summary = incident.summary.clone();
        assert!(
            runtime.notice_has_details(incident, &summary),
            "distinct diagnostic must stay expandable: {raw}"
        );
        let collapsed_buttons = button_labels(&runtime, incident);
        assert_eq!(
            collapsed_buttons.len(),
            1,
            "collapsed expandable notice must expose its toggle button: {raw}"
        );
        runtime.failure_ui.expanded.edit().insert(key.clone());
        runtime.cache_failure_preview(&key);
        let expanded_buttons = button_labels(&runtime, &runtime.failure_ui.incidents[0]);
        assert!(
            expanded_buttons
                .iter()
                .any(|label| label.starts_with("Copy original diagnostics for ")),
            "expanded notice must expose Copy details: {raw}, got {expanded_buttons:?}"
        );
    }
}

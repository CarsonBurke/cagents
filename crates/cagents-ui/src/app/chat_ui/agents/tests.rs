use super::super::test_support::{a11y_nodes, coded_key, mounted_chat};
use super::*;
use chat::ToolStatus::*;

fn child(id: &str, status: chat::ToolStatus, waiting: bool) -> chat::Subagent {
    chat::Subagent {
        id: id.into(),
        kind: format!("Agent {id}"),
        description: "A long task description told apart from its name".into(),
        status,
        waiting,
        model: None,
        detail: String::new(),
        background: true,
        items: Vec::new(),
    }
}

fn named(id: &str, kind: &str, status: chat::ToolStatus, waiting: bool) -> chat::Subagent {
    chat::Subagent {
        kind: kind.into(),
        ..child(id, status, waiting)
    }
}

/// `child` with a transcript that starts at `started` and last did
/// something at `last`.
fn active(mut child: chat::Subagent, started: u64, last: u64) -> chat::Subagent {
    let item = |id: &str, at: u64| {
        Arc::new(chat::Item {
            id: id.into(),
            role: chat::Role::Assistant,
            content: ItemContent::Text {
                text: "Working".into(),
                thinking: false,
                phase: Default::default(),
            },
            started_at: Some(at),
            at: Some(at),
        })
    };
    child.items = vec![item("first", started), item("last", last)];
    child
}

fn ids<'a>(rows: impl IntoIterator<Item = &'a Entry<'a>>) -> Vec<&'a str> {
    rows.into_iter()
        .map(|entry| match entry {
            Entry::Subagent(child) => child.id.as_str(),
            Entry::Agent(child) => child.name.as_deref().unwrap_or("agent"),
        })
        .collect()
}

fn labels(children: &[chat::Subagent], ordinals: &Ordinals) -> Vec<String> {
    children
        .iter()
        .map(|child| child_label(children, ordinals, child, CHILD_LABEL_CHARS).into_owned())
        .collect()
}

fn runtime_with(children: Vec<chat::Subagent>) -> (Runtime, Arc<ClientHandle>) {
    let (mut runtime, handle) = super::super::view::prepared_runtime_for_test(&[]);
    Arc::make_mut(&mut runtime.snapshot).subagents = children;
    runtime.child_ordinals.observe(&runtime.snapshot.subagents);
    (runtime, handle)
}

/// Each button the Agents section mounts, top to bottom: its control ID,
/// when it has one, and its accessible name.
fn mounted_buttons(runtime: &Runtime, width: f32) -> Vec<(Option<String>, String)> {
    use cosmic::iced::advanced::{Layout, layout, widget::Tree};
    let renderer = crate::app::tests::headless_renderer();
    let mut element = runtime.agents_view(&|_| false);
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, f32::INFINITY)),
    );
    let accessible =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, iced::mouse::Cursor::Unavailable);
    let mut buttons: Vec<_> = a11y_nodes(&accessible)
        .filter(|node| node.node().role() == iced_accessibility::accesskit::Role::Button)
        .map(|node| {
            let bounds = node.node().bounds().expect("mounted native bounds");
            assert!(
                bounds.x0 >= 0.0 && bounds.x1 <= f64::from(width) + 0.5,
                "{bounds:?} fits the section"
            );
            let id = match node.id() {
                iced_accessibility::A11yId::Widget(id) => card_control_id_name(runtime, id),
                _ => None,
            };
            (
                bounds.y0,
                id,
                node.node().label().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    buttons.sort_by(|a, b| a.0.total_cmp(&b.0));
    buttons
        .into_iter()
        .map(|(_, id, name)| (id, name))
        .collect()
}

/// The control name `id` was made from for this runtime's card, when it is
/// one of the Agents section's own.
fn card_control_id_name(runtime: &Runtime, id: &widget::Id) -> Option<String> {
    let card = runtime.target.card;
    runtime
        .snapshot
        .subagents
        .iter()
        .flat_map(|child| [row_control(&child.id), stop_control(&child.id)])
        .chain(runtime.activity.children.iter().map(started_control))
        .chain([FINISHED_CONTROL, more_control(false), more_control(true)].map(str::to_owned))
        .find(|control| card_control_id(card, control) == *id)
}

fn row_names(runtime: &Runtime) -> Vec<(String, String)> {
    mounted_buttons(runtime, 320.0)
        .into_iter()
        .filter_map(|(id, name)| Some((id?, name)))
        .collect()
}

// Names and numbers.

#[test]
fn duplicate_names_keep_their_number_when_states_reorder_the_rows() {
    let mut children = vec![
        named("a", "Explore", Running, false),
        named("b", "Explore", Running, false),
        named("c", "Explore", Succeeded, false),
    ];
    let mut ordinals = Ordinals::default();
    ordinals.observe(&children);
    assert_eq!(
        labels(&children, &ordinals),
        ["Explore", "Explore 2", "Explore 3"]
    );
    children[0].status = Succeeded;
    children[2].status = Running;
    ordinals.observe(&children);
    assert_eq!(
        ids(&Rows::of(&children, &Reports::new(), None).top),
        ["c", "b", "a"]
    );
    assert_eq!(
        labels(&children, &ordinals),
        ["Explore", "Explore 2", "Explore 3"]
    );
    // A publication the pane never installed numbers the same way.
    assert_eq!(
        labels(&children, &Ordinals::default()),
        ["Explore", "Explore 2", "Explore 3"]
    );
}

#[test]
fn only_tasks_that_read_the_same_are_numbered_apart() {
    let opening =
        "Review how the plan's persistence stages write, read back and migrate what they save";
    let children = vec![
        named("a", "Map the plugin hooks, part 4", Running, false),
        named("b", "Map the plugin hooks, part 5", Running, false),
        named("c", &format!("{opening}, stage 4"), Running, false),
        named("d", &format!("{opening}, stage 5"), Running, false),
    ];
    let shown: String = opening.chars().take(CHILD_LABEL_CHARS).collect();
    let shown = shown.trim_end();
    let mut ordinals = Ordinals::default();
    ordinals.observe(&children);
    for ordinals in [&ordinals, &Ordinals::default()] {
        assert_eq!(
            labels(&children, ordinals),
            [
                "Map the plugin hooks, part 4".to_owned(),
                "Map the plugin hooks, part 5".to_owned(),
                format!("{shown}…"),
                format!("{shown}… 2"),
            ]
        );
    }
}

#[test]
fn trimming_or_renaming_children_never_renumbers_the_rest() {
    // More children than the host keeps rich history for, the first of
    // them finished, as the runtime trims it.
    let mut children: Vec<_> = (0..40)
        .map(|index| {
            named(
                &format!("child-{index}"),
                if index % 2 == 0 { "Explore" } else { "Scout" },
                if index == 0 { Succeeded } else { Running },
                false,
            )
        })
        .collect();
    let (mut runtime, handle) = super::super::view::prepared_runtime_for_test(&[]);
    let publish = |runtime: &mut Runtime, children: &[chat::Subagent]| {
        let mut snapshot = runtime.snapshot.as_ref().clone();
        snapshot.generation += 1;
        snapshot.subagents = children.to_vec();
        handle.publish_snapshot_for_test(snapshot);
        runtime.refresh();
        runtime
            .snapshot
            .subagents
            .iter()
            .map(|child| {
                (
                    child.id.clone(),
                    runtime.child_label(child, CHILD_LABEL_CHARS).into_owned(),
                )
            })
            .collect::<HashMap<_, _>>()
    };
    let before = publish(&mut runtime, &children);
    assert_eq!(before["child-0"], "Explore");
    assert_eq!(before["child-2"], "Explore 2");
    assert_eq!(before["child-3"], "Scout 2");
    children.remove(0);
    let trimmed = publish(&mut runtime, &children);
    assert_eq!(trimmed.len(), 39);
    for (id, label) in &trimmed {
        assert_eq!(label, &before[id], "{id} kept its number after a trim");
    }
    // A rename numbers only the renamed child; a newcomer takes the lowest
    // number its name has free.
    children[1].kind = "Scout".into();
    children.push(named("late", "Explore", Running, false));
    let renamed = publish(&mut runtime, &children);
    assert_eq!(renamed["child-1"], "Scout");
    assert_eq!(renamed["child-2"], "Scout 21");
    assert_eq!(renamed["late"], "Explore");
    for (id, label) in &trimmed {
        if id != "child-2" {
            assert_eq!(&renamed[id], label, "{id} kept its number after a rename");
        }
    }
}

#[test]
fn literal_numbered_names_and_long_names_stay_distinct() {
    let long = "A very long agent name that cannot fit";
    let children = vec![
        named("a", "Explore", Running, false),
        named("b", "Explore 2", Running, false),
        named("c", "Explore", Running, false),
        named("d", long, Running, false),
        named("e", long, Running, false),
    ];
    let mut ordinals = Ordinals::default();
    ordinals.observe(&children);
    assert_eq!(
        labels(&children, &ordinals),
        [
            "Explore",
            "Explore 2",
            "Explore 3",
            "A very long agent name that cannot fit",
            "A very long agent name that cannot fit 2",
        ]
    );
}

#[test]
fn names_with_equivalent_markdown_keep_their_ordinals() {
    let mut children = [
        named("first", "**Explore**", Running, false),
        named("second", "`Explore`", Running, false),
    ];
    let mut ordinals = Ordinals::default();
    ordinals.observe(&children);
    assert_eq!(labels(&children, &ordinals), ["Explore", "Explore 2"]);
    assert!(matches!(
        ordinals.name(&children[1]),
        Cow::Borrowed("Explore")
    ));
    children[1].kind = "_Explore_".into();
    children.swap(0, 1);
    ordinals.observe(&children);
    assert_eq!(labels(&children, &ordinals), ["Explore 2", "Explore"]);
}

/// #4231: a task written in markdown reads as its words wherever one line
/// of it names or describes its subagent: the row of a child named by it,
/// another child's description, and the failure notice.
#[test]
fn a_task_in_markdown_reads_as_its_words_on_one_line() {
    let task = "Run `make check` in the **project** and report whether it passes.";
    let plain = "Run make check in the project and report whether it passes.";
    let with_task = |id: &str, kind: &str, status| chat::Subagent {
        description: format!("{task}\nThen say what `rollback-receipt` printed."),
        ..named(id, kind, status, false)
    };
    let (runtime, _handle) = runtime_with(vec![
        // Codex names a subagent only by a nickname, others by nothing.
        with_task("nicknamed", "Hume", Running),
        with_task("unnamed", "", Running),
        with_task("failed", "", Failed),
    ]);
    let children = &runtime.snapshot.subagents;
    assert_eq!(runtime.child_name(&children[1]), plain);
    assert_eq!(runtime.child_label(&children[0], 80), "Hume");
    let rows = row_names(&runtime);
    assert_eq!(rows.len(), 3, "{rows:?}");
    for (_, name) in &rows {
        assert!(!name.contains('`') && !name.contains("**"), "{name}");
        assert!(name.contains("Run make check in the project"), "{name}");
        assert!(!name.contains("rollback"), "only its first line: {name}");
    }
    assert_eq!(
        Runtime::agent_failure_task(&children[2]),
        plain,
        "the failure notice names it by its task"
    );
}

/// #5351: two unnamed children whose tasks read alike past what a name
/// keeps are told apart by number, which stays in each row's accessible
/// name.
#[test]
fn namesake_rows_keep_their_number_in_their_accessible_names() {
    let opening =
        "Audit-the-release-checklist-and-confirm-every-signed-artifact-matches-its-manifest-entry";
    let task = |id: &str, ending: &str| chat::Subagent {
        description: format!("{opening} then {ending}"),
        ..named(id, "", Running, false)
    };
    let (runtime, _handle) = runtime_with(vec![
        task("first", "report the mismatches"),
        task("second", "fix the mismatches"),
    ]);
    let rows: HashMap<_, _> = row_names(&runtime).into_iter().collect();
    let first = &rows[&row_control("first")];
    let second = &rows[&row_control("second")];
    assert_ne!(first, second, "namesakes need distinct accessible names");
    let preview: String = opening.chars().take(CHILD_LABEL_CHARS).collect();
    assert!(
        second.starts_with(&format!("{preview}… 2 · Working")),
        "{second}"
    );
    assert!(
        first.starts_with(&format!("{preview}… · Working")),
        "{first}"
    );
    for (name, ending) in [(first, "report"), (second, "fix")] {
        assert!(
            name.contains(&format!("Task: {opening} then {ending} the mismatches")),
            "{name}"
        );
    }
}

// States and their glyphs.

#[test]
fn only_a_failed_child_is_marked_as_failing() {
    for (status, icon) in [
        (Failed, Icon::Error),
        (Stopped, Icon::Ended),
        (Ended, Icon::Ended),
        (Succeeded, Icon::Check),
    ] {
        assert_eq!(
            child_icon(&child("child", status, false), Provider::Claude),
            icon,
            "{status:?}"
        );
    }
}

/// A subagent a usage limit stopped carries the limit's mark, whether it
/// failed on the limit or waits it out; any other failure keeps the error
/// mark.
#[test]
fn a_child_stopped_by_a_usage_limit_carries_the_limits_mark() {
    let limit = "You've hit your limit · resets 6pm";
    let with = |status, waiting, detail: &str| chat::Subagent {
        detail: detail.into(),
        ..child("child", status, waiting)
    };
    assert_eq!(
        child_icon(&with(Failed, false, limit), Provider::Claude),
        Icon::UsageLimit
    );
    assert_eq!(
        child_icon(&with(Running, true, limit), Provider::Claude),
        Icon::UsageLimit
    );
    assert_eq!(
        child_icon(
            &with(Failed, false, "connection reset by peer"),
            Provider::Claude
        ),
        Icon::Error
    );
    // Finished work that once mentioned a limit is finished.
    assert_eq!(
        child_icon(&with(Succeeded, false, limit), Provider::Claude),
        Icon::Check
    );
}

#[test]
fn a_child_waiting_on_background_work_stays_with_the_working_and_out_of_attention() {
    let waiting = child("waiting", Waiting, false);
    assert_eq!(Section::of(&waiting), Section::Working);
    // Its own glyph: the one for waiting on the reader would ask for them.
    assert_eq!(
        child_icon(&waiting, Provider::Claude),
        Icon::AgentBackground
    );
    assert_eq!(
        Section::of(&child("asking", Running, true)),
        Section::Attention
    );
    assert_eq!(
        Section::of(&child("failed", Failed, false)),
        Section::Attention
    );
    let children = vec![
        waiting,
        child("working", Running, false),
        child("asking", Running, true),
    ];
    assert_eq!(
        ids(&Rows::of(&children, &Reports::new(), None).top),
        ["asking", "working", "waiting"]
    );
}

/// #3818: a subagent the person denied is their settled answer. It keeps
/// its neutral mark and goes with the finished work rather than asking for
/// attention.
#[test]
fn a_denied_child_goes_with_finished_work_not_attention() {
    let denied = child("denied", Denied, false);
    assert_eq!(Section::of(&denied), Section::Finished);
    assert_eq!(child_icon(&denied, Provider::Claude), Icon::Unavailable);
    let children = vec![
        named("denied", "Reviewer", Denied, false),
        named("live", "Explore", Running, false),
        named("broken", "Builder", Failed, false),
    ];
    assert_eq!(
        ids(&Rows::of(&children, &Reports::new(), None).top),
        ["broken", "live", "denied"],
        "a failure asks for attention; a denial is listed with finished work"
    );
}

#[test]
fn a_listed_unloaded_child_claims_no_outcome() {
    let mut running = active(child("running", Running, false), 1, 1);
    running.detail = chat::UNLOADED_CHILD_RUNNING.into();
    let mut settled = child("settled", Succeeded, false);
    settled.detail = chat::UNLOADED_CHILD.into();
    for child in [&running, &settled] {
        assert_eq!(Section::of(child), Section::Earlier);
        assert_eq!(child_icon(child, Provider::Claude), Icon::History);
    }
    let (runtime, _handle) = runtime_with(vec![running.clone(), settled.clone()]);
    let work = super::super::view::AgentWork::default();
    assert_eq!(work.caption(&running), chat::UNLOADED_CHILD_RUNNING);
    assert_eq!(work.caption(&settled), chat::UNLOADED_CHILD);
    // Neither is live, so neither offers Stop.
    assert!(!runtime.stoppable(&running));
    let rows = row_names(&runtime);
    assert!(
        rows.iter()
            .all(|(id, _)| !id.starts_with("chat-agent-stop-")),
        "{rows:?}"
    );
}

// Order, fold and hold.

/// The section lists what needs the reader, then what works, then what
/// finished, each newest first: a working child by when it started, any
/// other by when it last did something.
#[test]
fn each_group_leads_with_its_newest() {
    let minute = 60_000;
    let children = vec![
        active(child("old-working", Running, false), minute, 9 * minute),
        active(child("new-working", Running, false), 5 * minute, 6 * minute),
        active(child("old-done", Succeeded, false), minute, 2 * minute),
        active(child("new-done", Succeeded, false), minute, 8 * minute),
        active(child("old-asking", Running, true), minute, 3 * minute),
        active(child("new-failed", Failed, false), minute, 7 * minute),
        child("undated-done", Succeeded, false),
    ];
    assert_eq!(
        ids(&Rows::of(&children, &Reports::new(), None).top),
        [
            "new-failed",
            "old-asking",
            "new-working",
            "old-working",
            "new-done",
            "old-done",
            "undated-done",
        ]
    );
}

/// A finished child whose transcript was trimmed away is dated by the
/// report it sent the conversation, found under the ID it is listed by.
#[test]
fn a_finished_child_is_dated_by_its_report() {
    let minute = 60_000;
    let report = |id: &str, sender: &str, at: u64| chat::Item {
        id: id.into(),
        role: chat::Role::User,
        content: ItemContent::Delivery {
            kind: chat::DeliveryKind::Report,
            from: "general-purpose".into(),
            sender: sender.into(),
            summary: format!("Agent \"{sender}\" finished"),
            body: String::new(),
        },
        started_at: None,
        at: Some(at),
    };
    let children = vec![
        child("early", Succeeded, false),
        active(child("late", Succeeded, false), 0, 10 * minute),
        child("quiet", Succeeded, false),
    ];
    let (mut runtime, _handle) =
        super::super::view::prepared_runtime_for_test(&[report("r", "agent-early", 20 * minute)]);
    runtime.agent_addresses = Arc::new(
        [("agent-early".to_owned(), "early".to_owned())]
            .into_iter()
            .collect(),
    );
    Arc::make_mut(&mut runtime.snapshot).subagents = children;
    assert_eq!(ids(&runtime.agent_rows().top), ["early", "late", "quiet"]);
}

/// Finished work folds behind one row once there is more of it than a
/// few, under everything still going, and the row says how much.
#[test]
fn finished_subagents_fold_beyond_a_few() {
    let few: Vec<_> = (0..FOLD_AFTER)
        .map(|index| child(&format!("done-{index}"), Succeeded, false))
        .chain([child("live", Running, false)])
        .collect();
    let rows = Rows::of(&few, &Reports::new(), None);
    assert_eq!(rows.top.len(), FOLD_AFTER + 1);
    assert!(rows.folded.is_empty());

    let mut many = few.clone();
    many.push(child("done-more", Ended, false));
    let rows = Rows::of(&many, &Reports::new(), None);
    assert_eq!(ids(&rows.top), ["live"]);
    assert_eq!(rows.folded.len(), FOLD_AFTER + 1);

    let (mut runtime, _handle) = runtime_with(many);
    let finished = card_control_id(runtime.target.card, FINISHED_CONTROL);
    let names = mounted_buttons(&runtime, 320.0);
    assert_eq!(
        names
            .iter()
            .map(|(id, _)| id.as_deref().unwrap_or(""))
            .collect::<Vec<_>>(),
        [row_control("live").as_str(), FINISHED_CONTROL],
        "{names:?}"
    );
    assert_eq!(names[1].1, "4 finished subagents, hidden");
    runtime.finished_agents_shown = true;
    let names = mounted_buttons(&runtime, 320.0);
    assert_eq!(names.len(), 2 + FOLD_AFTER + 1, "{names:?}");
    assert_eq!(names[1].1, "4 finished subagents, shown");
    assert!(names[2..].iter().all(|(id, _)| {
        id.as_deref()
            .is_some_and(|id| id.starts_with("chat-agent-"))
    }));
    drop(finished);
}

/// #3642: a subagent finishing while the pointer is over the section moves
/// no row; one that starts takes a row after them; the section settles
/// once the pointer leaves.
#[test]
fn rows_hold_still_under_the_pointer_as_subagents_change() {
    let (mut runtime, _handle) = runtime_with(vec![
        child("asking", Running, true),
        child("first", Running, false),
        child("second", Running, false),
    ]);
    let before = ids(&runtime.agent_rows().top)
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    runtime.agents_hold = Some(runtime.agents_now());
    {
        let children = &mut Arc::make_mut(&mut runtime.snapshot).subagents;
        children[0].waiting = false;
        children[0].status = Succeeded;
        children.push(child("newcomer", Running, true));
    }
    runtime.follow_agents_hold();
    let held: Vec<_> = ids(&runtime.agent_rows().top)
        .into_iter()
        .map(str::to_owned)
        .collect();
    assert_eq!(held[..3], before[..], "held rows keep their places");
    assert_eq!(held[3], "newcomer", "a new row follows them");
    // A further change keeps the newcomer where it arrived.
    Arc::make_mut(&mut runtime.snapshot).subagents[1].status = Succeeded;
    runtime.follow_agents_hold();
    assert_eq!(ids(&runtime.agent_rows().top), held);
    runtime.agents_hold = None;
    assert_eq!(
        ids(&runtime.agent_rows().top),
        ["newcomer", "second", "first", "asking"]
    );
}

/// A held finished row stays above the fold even once enough finished to
/// fold, so it does not drop from under the pointer.
#[test]
fn a_held_row_keeps_its_side_of_the_fold() {
    let mut children: Vec<_> = (0..FOLD_AFTER)
        .map(|index| child(&format!("done-{index}"), Succeeded, false))
        .collect();
    children.push(child("live", Running, false));
    let hold = Hold::of(&Rows::of(&children, &Reports::new(), None));
    children[FOLD_AFTER].status = Succeeded;
    let rows = Rows::of(&children, &Reports::new(), Some(&hold));
    assert_eq!(rows.top.len(), FOLD_AFTER + 1);
    assert!(rows.folded.is_empty());
    assert_eq!(
        Rows::of(&children, &Reports::new(), None).folded.len(),
        FOLD_AFTER + 1
    );
}

// The section's badge, rows and controls.

#[test]
fn the_badge_counts_live_work_in_the_attention_tone_when_one_needs_the_reader() {
    let count = |children| runtime_with(children).0.agents_count();
    assert_eq!(count(vec![]), None);
    assert_eq!(count(vec![child("done", Succeeded, false)]), None);
    assert_eq!(
        count(vec![
            child("a", Running, false),
            child("b", Waiting, false),
            child("c", Succeeded, false),
        ]),
        Some((2, false, "2 subagents running".to_owned()))
    );
    assert_eq!(
        count(vec![child("a", Running, false), child("b", Running, true)]),
        Some((2, true, "2 subagents running, 1 needs attention".to_owned()))
    );
    assert_eq!(
        count(vec![child("a", Failed, false)]),
        Some((1, true, "1 subagent needs attention".to_owned()))
    );
}

/// A subagent's model shows only where it is not the conversation's own,
/// however the provider spells the conversation's, and by the name the
/// model picker gives it.
#[test]
fn a_row_names_its_model_only_where_it_differs() {
    let (mut runtime, _handle) = runtime_with(vec![]);
    {
        let snapshot = Arc::make_mut(&mut runtime.snapshot);
        snapshot.active_model = Some(chat::ActiveModel {
            id: "claude-opus-4-1[1m]".into(),
            label: "Opus 4.1".into(),
            reasoning: None,
            default_reasoning: None,
            aliases: vec!["default".into()],
        });
        snapshot.models = vec![chat::Model {
            id: "claude-haiku-4-5".into(),
            label: "Haiku 4.5".into(),
            reasoning: Vec::new(),
        }];
    }
    let with_model = |model: Option<&str>| chat::Subagent {
        model: model.map(str::to_owned),
        ..child("child", Running, false)
    };
    for own in [
        None,
        Some(""),
        Some("claude-opus-4-1[1m]"),
        Some("Opus 4.1"),
        Some("opus"),
        Some("DEFAULT"),
    ] {
        assert_eq!(
            runtime.other_model(with_model(own).model.as_deref()),
            None,
            "{own:?}"
        );
    }
    assert_eq!(
        runtime
            .other_model(with_model(Some("claude-haiku-4-5")).model.as_deref())
            .as_deref(),
        Some("Haiku 4.5")
    );
    assert_eq!(
        runtime
            .other_model(with_model(Some("sonnet")).model.as_deref())
            .as_deref(),
        Some("sonnet")
    );
}

/// Each row is named by what a person reads in it, never by its provider's
/// ID, and a live one offers Stop where the provider can stop it alone.
#[test]
fn rows_are_named_for_people_and_offer_stop_to_live_work() {
    let (mut runtime, _handle) = runtime_with(vec![
        named("toolu_01ABCDEF", "Explore", Running, false),
        named("toolu_02GHIJKL", "Reviewer", Succeeded, false),
    ]);
    Arc::make_mut(&mut runtime.snapshot)
        .capabilities
        .stop_subagent = true;
    let buttons = mounted_buttons(&runtime, 320.0);
    for (_, name) in &buttons {
        assert!(!name.contains("toolu_"), "{name}");
    }
    let controls: Vec<_> = buttons.iter().filter_map(|(id, _)| id.clone()).collect();
    assert!(
        controls.contains(&stop_control("toolu_01ABCDEF")),
        "{buttons:?}"
    );
    assert!(
        !controls.contains(&stop_control("toolu_02GHIJKL")),
        "{buttons:?}"
    );
    let stop = buttons
        .iter()
        .find(|(id, _)| id.as_deref() == Some(stop_control("toolu_01ABCDEF").as_str()))
        .unwrap();
    assert_eq!(stop.1, "Stop Explore");
    // Without the provider's say-so, nothing offers to stop one alone.
    Arc::make_mut(&mut runtime.snapshot)
        .capabilities
        .stop_subagent = false;
    assert!(mounted_buttons(&runtime, 320.0).iter().all(|(id, _)| {
        !id.as_deref()
            .is_some_and(|id| id.starts_with("chat-agent-stop-"))
    }));
}

/// A conversation with a thousand subagents mounts a page of rows, not a
/// thousand, and each press of "Show more" mounts one more page.
#[test]
fn a_thousand_subagents_mount_a_bounded_page() {
    let children: Vec<_> = (0..1000)
        .map(|index| named(&format!("child-{index}"), "Explore", Running, false))
        .collect();
    let (mut runtime, _handle) = runtime_with(children);
    let rows = |runtime: &Runtime| {
        mounted_buttons(runtime, 320.0)
            .into_iter()
            .filter_map(|(id, name)| Some((id?, name)))
            .collect::<Vec<_>>()
    };
    let shown = rows(&runtime);
    assert_eq!(shown.len(), PAGE + 1, "a page and the row past it");
    let (more, name) = shown.last().unwrap();
    assert_eq!(more, more_control(false));
    assert_eq!(
        name,
        &format!("Show {PAGE} more subagents, of {} not listed", 1000 - PAGE)
    );
    runtime.agents_limit += PAGE;
    assert_eq!(rows(&runtime).len(), 2 * PAGE + 1);
    runtime.agents_limit = usize::MAX;
    assert_eq!(rows(&runtime).len(), 1000);
}

/// "Show more" pressed with a key is gone once it has listed the last of its
/// side, and leaves the keyboard on the first row it listed that can be
/// pressed.
#[test]
fn show_more_hands_the_keyboard_to_an_agent_it_lists() {
    use crate::agent_execution::State;
    let (mut app, target, _handle) = mounted_chat(&[]);
    let control = |control: &str| card_control_id(target.card, control);
    // Newest first, and the first one past the page is closed for good.
    let finished: Vec<_> = (0..PAGE + 2)
        .map(|index| {
            let at = 10_000 - index as u64;
            let name = format!("done-{index}");
            started(&name, State::Succeeded, index == PAGE, at, Some(at))
        })
        .collect();
    // The provider lists the oldest first, and the section the newest.
    let live = row_control("child-0");
    let done = started_control(&finished[PAGE + 1]);
    let runtime = app.chat_runtime_mut(target).unwrap();
    Arc::make_mut(&mut runtime.snapshot).subagents = (0..=PAGE)
        .map(|index| named(&format!("child-{index}"), "Explore", Running, false))
        .collect();
    runtime.child_ordinals.observe(&runtime.snapshot.subagents);
    with_started(runtime, finished);
    runtime.finished_agents_shown = true;
    // Wide enough for the inspector to be beside the pane.
    drop(app.workspace.resize_viewport(1600.0));
    app.open_pane_inspector_now(target.card);
    for (folded, first) in [(false, live), (true, done)] {
        app.chat_runtime_mut(target).unwrap().agents_limit = PAGE;
        let mut window = crate::app::tests::Keyboard::new(&mut app);
        window.focus(&control(more_control(folded)));
        window.press(keyboard::key::Named::Enter);
        assert_eq!(window.focused(), Some(control(&first)));
    }
}

// Opening a transcript and coming back.

/// A row opens its subagent's transcript under a header that names it and
/// leads back, marked with what the conversation itself waits on; the way
/// back and Escape both return to the conversation.
#[test]
fn a_row_opens_the_transcript_and_the_header_or_escape_returns() {
    let (mut app, target, _handle) = mounted_chat(&[]);
    {
        let runtime = app.chat_runtime_mut(target).unwrap();
        Arc::make_mut(&mut runtime.snapshot).subagents =
            vec![named("scout", "Scout", Running, false)];
        runtime.child_ordinals.observe(&runtime.snapshot.subagents);
    }
    let runtime = app.chat_runtime(target).unwrap();
    assert!(runtime.subagent_bar(true).is_none());
    for back in [
        Message::ChatUi(Action::SelectSubagent(target, None)),
        Message::KeyEvent {
            event: coded_key(keyboard::key::Named::Escape, keyboard::key::Code::Escape),
            captured: false,
        },
    ] {
        drop(app.handle_chat_ui(Action::SelectSubagent(target, Some("scout".into()))));
        let runtime = app.chat_runtime(target).unwrap();
        assert_eq!(runtime.selected_subagent.as_deref(), Some("scout"));
        assert!(runtime.subagent_bar(true).is_some());
        drop(app.update(back));
        assert_eq!(
            app.chat_runtime(target).unwrap().selected_subagent,
            None,
            "back in the chat"
        );
    }
    // Escape a control took is that control's.
    drop(app.handle_chat_ui(Action::SelectSubagent(target, Some("scout".into()))));
    drop(app.update(Message::KeyEvent {
        event: coded_key(keyboard::key::Named::Escape, keyboard::key::Code::Escape),
        captured: true,
    }));
    assert_eq!(
        app.chat_runtime(target)
            .unwrap()
            .selected_subagent
            .as_deref(),
        Some("scout")
    );
}

/// The footer's failure notice and schedule mark open the inspector on
/// their sections.
#[test]
fn showing_a_section_opens_the_inspector_on_it() {
    let (mut app, target, _handle) = mounted_chat(&[]);
    let card = target.card;
    for section in [
        crate::app::context_sections::Section::Agents,
        crate::app::context_sections::Section::Scheduled,
    ] {
        app.context_sections.set_open(section, false);
        drop(app.handle_chat_ui(Action::ShowInInspector(target, section)));
        assert!(app.pane_inspectors.is_open(card), "{section:?}");
        assert!(app.context_sections.is_open(section), "{section:?}");
    }
}

/// The Agents, Running and Scheduled sections follow Work, each left out until it
/// has something to list.
#[test]
fn agents_running_and_scheduled_sections_show_only_with_something_to_list() {
    use crate::app::context_sections::Section;
    let (mut app, target, _handle) = mounted_chat(&[]);
    let card = target.card;
    let shown = |app: &Cagents| {
        app.context_section_order(card)
            .into_iter()
            .filter(|section| {
                matches!(
                    section,
                    Section::Agents | Section::Running | Section::Scheduled
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(shown(&app), []);
    let now = chat::now_ms().unwrap();
    {
        let runtime = app.chat_runtime_mut(target).unwrap();
        Arc::make_mut(&mut runtime.snapshot).schedule.wakeup = Some(chat::Wakeup {
            at: now + 10 * 60_000,
            reason: "watching CI run".into(),
            prompt: String::new(),
            missed: false,
        });
    }
    assert_eq!(shown(&app), [Section::Scheduled]);
    {
        let runtime = app.chat_runtime_mut(target).unwrap();
        Arc::make_mut(&mut runtime.snapshot).subagents = vec![child("done", Succeeded, false)];
    }
    assert_eq!(shown(&app), [Section::Agents, Section::Scheduled]);
    {
        let runtime = app.chat_runtime_mut(target).unwrap();
        Arc::make_mut(&mut runtime.snapshot).left_running =
            crate::agent::background::Tasks::new([crate::agent::background::Task::new(
                None,
                "npm run dev",
                true,
            )]);
    }
    assert_eq!(
        shown(&app),
        [Section::Agents, Section::Running, Section::Scheduled]
    );
    let all = app.context_section_order(card);
    let agents = all.iter().position(|section| *section == Section::Agents);
    if let Some(work) = all.iter().position(|section| *section == Section::Work) {
        assert!(Some(work) < agents, "{all:?}");
    }
}

/// Drawing the section again reads nothing new: the order and count are
/// read once for each publication, and again once a new one arrives.
#[test]
fn the_section_sorts_once_for_each_publication_not_each_frame() {
    let children: Vec<_> = (0..200)
        .map(|index| {
            let status = if index % 3 == 0 { Running } else { Succeeded };
            active(
                child(&format!("child-{index}"), status, false),
                index,
                index + 1,
            )
        })
        .collect();
    let (mut runtime, _handle) = runtime_with(children);
    let builds = |runtime: &Runtime| runtime.agents_memo.borrow().builds;
    for _ in 0..3 {
        drop(runtime.agents_view(&|_| false));
        drop(runtime.agents_count());
    }
    assert_eq!(builds(&runtime), 1);
    // Held by the pointer, it still reads nothing new.
    runtime.agents_hold = Some(runtime.agents_now());
    drop(runtime.agents_view(&|_| false));
    assert_eq!(builds(&runtime), 1);
    // A new publication is read once.
    Arc::make_mut(&mut runtime.snapshot).subagents[1].status = Running;
    runtime.follow_agents_hold();
    drop(runtime.agents_view(&|_| false));
    drop(runtime.agents_count());
    assert_eq!(builds(&runtime), 2);
    runtime.agents_hold = None;
    assert_eq!(
        runtime.agents_count().map(|(live, ..)| live),
        Some(68),
        "the count follows the publication"
    );
}

/// In a pane too narrow to dock it, the inspector covers the transcript;
/// opening a subagent from its row gives the pane back to show it.
#[test]
fn a_row_pressed_in_a_covering_inspector_shows_the_transcript() {
    use crate::design::InspectorLayout;
    use crate::workspace_widget::WorkspaceViewportEvent;
    let (mut app, target, _handle) = mounted_chat(&[]);
    let card = target.card;
    {
        let runtime = app.chat_runtime_mut(target).unwrap();
        Arc::make_mut(&mut runtime.snapshot).subagents =
            vec![named("scout", "Scout", Running, false)];
    }
    drop(app.update(Message::Viewport {
        generation: app.workspace_view_generation,
        event: WorkspaceViewportEvent::Resized(600.0),
    }));
    for again in [false, true] {
        app.open_pane_inspector_now(card);
        assert_eq!(
            app.pane_inspector_layout(card),
            Some(InspectorLayout::Overlay)
        );
        drop(app.handle_chat_ui(Action::SelectSubagent(target, Some("scout".into()))));
        app.settle_pane_inspectors();
        assert_eq!(
            app.chat_runtime(target)
                .unwrap()
                .selected_subagent
                .as_deref(),
            Some("scout")
        );
        assert_eq!(
            app.pane_inspector_layout(card),
            None,
            "the transcript is uncovered, {}",
            if again {
                "choosing it again"
            } else {
                "choosing it"
            }
        );
    }
}

/// Rows that are no longer drawn hear no pointer leave them, so folding the
/// section or closing the inspector ends the hold the pointer took on them.
#[test]
fn a_hold_ends_when_its_rows_are_no_longer_drawn() {
    use crate::app::context_sections::{Action as SectionAction, Section};
    let (mut app, target, _handle) = mounted_chat(&[]);
    let card = target.card;
    {
        let runtime = app.chat_runtime_mut(target).unwrap();
        Arc::make_mut(&mut runtime.snapshot).subagents = vec![child("a", Running, false)];
    }
    app.open_pane_inspector_now(card);
    let hold = |app: &mut Cagents| {
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.agents_hold = Some(runtime.agents_now());
    };
    let held = |app: &Cagents| app.chat_runtime(target).unwrap().agents_hold.is_some();
    hold(&mut app);
    app.sync_pane_inspectors();
    assert!(held(&app), "drawn, the rows stay held");

    drop(app.update(Message::ContextSection(SectionAction::Toggle(
        Section::Agents,
    ))));
    assert!(!app.context_sections.is_open(Section::Agents));
    assert!(!held(&app), "folding the section ends it");
    drop(app.update(Message::ContextSection(SectionAction::Toggle(
        Section::Agents,
    ))));

    hold(&mut app);
    drop(app.set_pane_inspector_open(card, false));
    app.settle_pane_inspectors();
    assert!(!held(&app), "closing the inspector ends it");
}

/// An agent the conversation started through cagents, in `state`, started
/// at `started` and finished at `finished`, in Unix milliseconds.
pub(in crate::app) fn started(
    name: &str,
    state: crate::agent_execution::State,
    closed: bool,
    started: u64,
    finished: Option<u64>,
) -> Child {
    Child {
        agent: crate::model::AgentId::new(),
        name: Some(name.into()),
        task: Some(format!("{name} the build")),
        provider: crate::agent::Provider::Claude,
        model: None,
        reasoning_effort: None,
        surface: crate::agent_execution::Surface::Chat,
        placement: crate::agent_execution::Placement::Channel(crate::model::ChannelId::new()),
        session: None,
        created_ms: started,
        closed,
        run: crate::agent_execution::children::ChildRun {
            id: crate::model::RunId::new(),
            state,
            accepted_ms: started,
            started_ms: Some(started),
            finished_ms: finished,
            report: String::new(),
            report_truncated: false,
            diagnostic: None,
            input_tokens: 0,
            output_tokens: 0,
        },
    }
}

fn with_started(runtime: &mut Runtime, children: Vec<Child>) {
    runtime.set_activity(Arc::new(crate::app::chat_activity::Listing {
        children,
        ..Default::default()
    }));
}

/// Agents the conversation started through cagents are listed with its
/// subagents, by the same groups and newest first; the badge counts them
/// as agents, and a row says it opens the agent's own pane.
#[test]
fn started_agents_join_the_groups_and_open_their_own_panes() {
    use crate::agent_execution::State;
    let (mut runtime, _handle) =
        runtime_with(vec![active(child("sub", Running, false), 2_000, 2_500)]);
    with_started(
        &mut runtime,
        vec![
            started("Builder", State::Running, false, 3_000, None),
            started("Asker", State::Waiting, false, 1_000, None),
            started("Done", State::Succeeded, true, 500, Some(900)),
        ],
    );
    assert!(runtime.lists_agents());
    let names: Vec<_> = runtime
        .agent_rows()
        .top
        .iter()
        .map(|entry| match entry {
            Entry::Subagent(child) => child.id.clone(),
            Entry::Agent(child) => child.name.clone().unwrap(),
        })
        .collect();
    assert_eq!(names, ["Asker", "Builder", "sub", "Done"]);
    assert_eq!(
        runtime.agents_count(),
        Some((3, true, "3 agents running, 1 needs attention".to_owned()))
    );
    let rows = row_names(&runtime);
    let builder = &runtime.activity.children[0];
    let (_, name) = rows
        .iter()
        .find(|(id, _)| *id == started_control(builder))
        .expect("an open agent's row is a control");
    assert!(name.starts_with("Builder · Running"), "{name}");
    assert!(name.ends_with(", opens its pane"), "{name}");
    // A closed agent is listed for what it did, with nothing to open.
    let done = &runtime.activity.children[2];
    let (_, name) = rows
        .iter()
        .find(|(id, _)| *id == started_control(done))
        .expect("a closed agent's row is still listed");
    assert_eq!(name, "Done · Finished · closed");
}

/// Agents started through cagents can be any provider's, so once the list
/// holds one every row shows its provider's mark, and one of another provider
/// than the conversation's names it in words too. A list of only the
/// conversation's own subagents, which are all its provider's, shows none.
#[test]
fn rows_show_whose_each_agent_is_once_the_list_holds_started_agents() {
    use crate::agent::Provider;
    use crate::agent_execution::State;
    let (mut runtime, _handle) =
        runtime_with(vec![active(child("sub", Running, false), 2_000, 2_500)]);
    assert!(!runtime.marks_providers());
    // The conversation's own model, which an agent of its provider needn't
    // name, and one of another provider's by the same name must.
    Arc::make_mut(&mut runtime.snapshot).selected_model = Some("shared-model".into());
    let own = runtime.session.launch.provider;
    let mut same = started("Same", State::Running, false, 3_000, None);
    same.provider = own;
    same.model = Some("shared-model".into());
    let other = Provider::ALL
        .into_iter()
        .find(|provider| *provider != own)
        .unwrap();
    let mut elsewhere = started("Elsewhere", State::Running, false, 1_000, None);
    elsewhere.provider = other;
    elsewhere.model = Some("shared-model".into());
    let mut by_default = started("Default", State::Running, false, 500, None);
    by_default.provider = other;
    with_started(&mut runtime, vec![same, elsewhere, by_default]);
    assert!(runtime.marks_providers());
    let rows = row_names(&runtime);
    let names: Vec<_> = runtime
        .activity
        .children
        .iter()
        .map(|child| {
            rows.iter()
                .find(|(id, _)| *id == started_control(child))
                .map(|(_, name)| name.as_str())
                .unwrap()
        })
        .collect();
    let label = other.label();
    assert_eq!(
        names,
        [
            "Same · Running, opens its pane".to_owned(),
            format!("Elsewhere · Running · {label} · shared-model, opens its pane"),
            format!("Default · Running · {label}, opens its pane"),
        ]
    );
}

#[test]
fn rows_and_tooltips_name_models_in_human_words_across_providers() {
    use crate::agent::Provider;
    use crate::agent_execution::State;
    use std::collections::BTreeMap;

    let mut sub = child("sub", Running, false);
    sub.model = Some("claude-haiku-4-5-20251001".into());
    let (mut runtime, _handle) = runtime_with(vec![active(sub, 2_000, 2_500)]);
    Arc::make_mut(&mut runtime.snapshot).models = vec![chat::Model {
        id: "haiku".into(),
        label: "Haiku 4.5".into(),
        reasoning: Vec::new(),
    }];
    let mut catalogs = BTreeMap::new();
    catalogs.insert(
        Provider::Antigravity,
        vec![chat::Model {
            id: "gemini-4-neon".into(),
            label: "Gemini 4 Neon".into(),
            reasoning: vec!["low".into(), "high".into(), "xhigh".into()],
        }],
    );
    runtime
        .model_catalogs
        .replace(Arc::new(view::ModelCatalogs::new(1, catalogs)));

    let mut neon = started("neon2", State::Running, false, 3_000, None);
    neon.provider = Provider::Antigravity;
    neon.model = Some("gemini-4-neon-xhigh".into());
    with_started(&mut runtime, vec![neon]);

    let rows = row_names(&runtime);
    let neon_row = rows
        .iter()
        .find(|(id, _)| *id == started_control(&runtime.activity.children[0]))
        .map(|(_, name)| name.as_str())
        .unwrap();
    assert_eq!(
        neon_row,
        "neon2 · Running · Antigravity · Gemini 4 Neon · Extra high, opens its pane"
    );
    let sub_description = runtime.child_description(&runtime.snapshot.subagents[0], "sub");
    assert!(
        sub_description.contains("Model: Haiku 4.5"),
        "{sub_description}"
    );
    assert!(
        !sub_description.contains("claude-haiku-4-5-20251001"),
        "{sub_description}"
    );
}

/// The row of a closed agent whose chat this window closed can be pressed,
/// says that it opens, and reopens the chat. One this window kept nothing of
/// stays a disabled row that says only what the agent did.
#[test]
fn a_closed_agents_row_reopens_the_chat_this_window_closed() {
    use super::super::test_support::{centre, click};
    use crate::agent_execution::State;
    use cosmic::iced::advanced::{Layout, layout, widget::Tree};
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let (mut app, target, _handle) = mounted_chat(&[]);
    app.workspace_model.identity = uuid::Uuid::new_v4();
    let kept = started("Kept", State::Succeeded, true, 500, Some(900));
    let gone = started("Gone", State::Succeeded, true, 400, Some(800));
    let agent = kept.agent;
    let provider = crate::agent::Provider::Claude;
    let mut session = chat::fresh_session(
        provider,
        crate::model::TerminalId::new(),
        root,
        &crate::account::Account::system(provider),
    )
    .unwrap();
    let conversation = Some("f0e49307-af96-4edd-b23f-60b185fe4fea".to_owned());
    session.launch.session_id = conversation.clone();
    session.proof = Some(crate::model::HostSessionProof {
        host_session_id: "closed-owner".into(),
        boot_id: "closed-boot".into(),
        host_incarnation: "closed-incarnation".into(),
    });
    Arc::make_mut(&mut app.durable).cards.push(CardState {
        id: CardId::from_uuid(agent.as_uuid()),
        kind: CardKind::Chat(session),
        existence: crate::app::project_ui::removed_existence("closed by user"),
        ..crate::app::tests::terminal_card_state()
    });
    with_started(app.chat_runtime_mut(target).unwrap(), vec![kept, gone]);

    let mut messages = Vec::new();
    {
        let renderer = crate::app::tests::headless_renderer();
        let runtime = app.chat_runtime(target).unwrap();
        let mut element = runtime.agents_view(&|agent| app.closed_agent_reopens(agent));
        let mut tree = Tree::new(element.as_widget());
        let size = iced::Size::new(320.0, 400.0);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, size),
        );
        let accessible = element.as_widget().a11y_nodes(
            Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        let rows: Vec<_> = a11y_nodes(&accessible)
            .map(|node| node.node())
            .filter(|node| node.role() == iced_accessibility::accesskit::Role::Button)
            .map(|node| {
                (
                    node.label().unwrap_or_default().to_owned(),
                    node.is_disabled(),
                    centre(node.bounds().unwrap()),
                )
            })
            .collect();
        let told: Vec<_> = rows
            .iter()
            .map(|(name, disabled, _)| (name.as_str(), *disabled))
            .collect();
        assert_eq!(
            told,
            [
                ("Kept · Finished · closed, opens its pane", false),
                ("Gone · Finished · closed", true),
            ]
        );
        for (_, _, at) in rows {
            click(
                &mut element,
                &mut tree,
                Layout::new(&node),
                &renderer,
                iced::mouse::Cursor::Available(at),
                &iced::Rectangle::with_size(size),
                &mut messages,
            );
        }
    }
    let pressed: Vec<_> = messages
        .into_iter()
        .filter_map(|message| match message {
            Message::ChatUi(action @ Action::OpenStartedAgent(..)) => Some(action),
            _ => None,
        })
        .collect();
    assert!(
        matches!(pressed[..], [Action::OpenStartedAgent(at, id)] if at == target && id == agent),
        "{pressed:?}"
    );
    for action in pressed {
        drop(app.handle_chat_ui(action));
    }
    let reopened = app.durable.cards.iter().filter(|card| {
        card.existence.is_open()
            && matches!(&card.kind, CardKind::Chat(session)
                if session.launch.session_id == conversation)
    });
    assert_eq!(reopened.count(), 1);
}

/// Pressing an open agent's row goes to its pane, and says so when this
/// computer does not have it open.
#[test]
fn opening_a_started_agent_goes_to_its_pane() {
    let (mut app, target, _handle) = mounted_chat(&[]);
    drop(app.handle_chat_ui(Action::OpenStartedAgent(
        target,
        crate::model::AgentId::new(),
    )));
    let notice = app.status.take().expect("a notice");
    assert!(
        format!("{notice:?}").contains("not open on this computer"),
        "{notice:?}"
    );

    // One the daemon has not started, nor placed a pane for, says so.
    let waiting = crate::agent_execution::Agent::fixture_placed_in(crate::model::ChannelId::new());
    app.workspace_model.agents.push(waiting.clone());
    drop(app.handle_chat_ui(Action::OpenStartedAgent(target, waiting.id)));
    let notice = format!("{:?}", app.status.take().expect("a notice"));
    assert!(notice.contains("has not started yet"), "{notice}");

    // One that has started but whose session another pane already shows
    // is placed in no single view; that pane is brought forward instead of
    // the agent being refused.
    let mut started =
        crate::agent_execution::Agent::fixture_placed_in(crate::model::ChannelId::new());
    let alias = crate::app::tests::terminal_card_state();
    let CardKind::Terminal(console) = alias.kind.clone() else {
        unreachable!()
    };
    started.spec.surface = crate::agent_execution::Surface::Terminal;
    started.console = Some(console);
    app.workspace_model
        .views
        .push(crate::workspace_model::views::View {
            scope: crate::workspace_model::views::Scope::Channel(
                started.channel().expect("placed in a channel"),
            ),
            revision: 1,
            panes: vec![
                crate::workspace_model::views::Pane::from_card(&alias, None).expect("a pane"),
            ],
            retired: Vec::new(),
            chat_pane_successions: Vec::new(),
        });
    assert!(app.workspace_model.agent_view_scope(&started).is_none());
    app.workspace_model.agents.push(started.clone());
    drop(app.handle_chat_ui(Action::OpenStartedAgent(target, started.id)));
    if let Some(notice) = app.status.take() {
        let notice = format!("{notice:?}");
        assert!(
            !notice.contains("no longer available") && !notice.contains("not started"),
            "{notice}"
        );
    }
}

/// One that ended before it started has no pane to show. Its row opens its
/// whole prompt in a new chat, unsent, where it can be started again.
#[test]
fn an_agent_that_never_started_opens_its_prompt_in_a_new_chat() {
    use crate::agent_execution::{Accepted, Agent, Destination, Run, State, Submit, Submitted};
    let (mut app, target, _handle) = mounted_chat(&[]);
    let folder = tempfile::tempdir().unwrap();
    let mut agent = Agent::fixture_placed_in(crate::model::ChannelId::new());
    agent.spec.target.directory = folder.path().to_owned();
    app.workspace_model.agents.push(agent.clone());
    let mut child = started("Builder", State::Failed, false, 1_000, Some(2_000));
    child.agent = agent.id;
    let runtime = app.chat_runtime_mut(target).unwrap();
    with_started(runtime, vec![child.clone()]);
    let rows = row_names(runtime);
    let (_, name) = rows
        .iter()
        .find(|(id, _)| *id == started_control(&child))
        .expect("its row is a control");
    assert!(name.contains("its prompt in a new chat"), "{name}");
    drop(app.handle_chat_ui(Action::OpenStartedAgent(target, agent.id)));
    assert!(app.status.take().is_none(), "it is not said to wait");

    let prompt = "Fix the build\n\nThen run its tests, and say what you changed.";
    let read = |agent: &Agent| Action::UnstartedAgentRead {
        target,
        agent: agent.id,
        read: Ok(Some(Box::new(Submitted {
            request: Submit {
                name: None,
                destination: Destination::New(agent.spec.clone()),
                prompt: prompt.into(),
                idempotency_key: "spawned".into(),
            },
            accepted: Accepted {
                agent: agent.clone(),
                run: Run {
                    id: child.run.id,
                    agent: agent.id,
                    state: State::Failed,
                    revision: 1,
                    accepted_ms: 1_000,
                    started_ms: None,
                    finished_ms: None,
                    provider_key: None,
                    result: Default::default(),
                },
                created: false,
            },
        }))),
    };
    // The daemon has something of it, or it still waits: shown as any other.
    let cards = app.cards.len();
    drop(app.handle_chat_ui(Action::UnstartedAgentRead {
        target,
        agent: agent.id,
        read: Ok(None),
    }));
    let notice = format!("{:?}", app.status.take().expect("a notice"));
    assert!(notice.contains("has not started yet"), "{notice}");
    assert_eq!(app.cards.len(), cards);

    drop(app.handle_chat_ui(read(&agent)));
    let opened = app.workspace.focused().expect("the new chat is shown");
    assert_ne!(opened, target.card);
    let Some(CardRuntime::Chat(draft)) = app.cards.get(&opened) else {
        panic!("a chat");
    };
    assert!(draft.is_draft(), "nothing is sent");
    assert_eq!(draft.composer.text().trim_end(), prompt);
    assert_eq!(draft.session.launch.recipe.working_directory, folder.path());

    // Pressed again, that chat is shown rather than another opened.
    let cards = app.cards.len();
    drop(app.handle_chat_ui(read(&agent)));
    assert_eq!(app.cards.len(), cards);
    assert_eq!(app.workspace.focused(), Some(opened));

    // Another provider's agent, asked the same in the same folder, gets a chat
    // of its own, and each goes back to its own.
    let mut other = agent.clone();
    other.id = crate::model::AgentId::new();
    other.spec.provider = Provider::Codex;
    drop(app.handle_chat_ui(read(&other)));
    let beside = app.workspace.focused().expect("the new chat is shown");
    assert_ne!(beside, opened);
    for (agent, chat, provider) in [
        (&agent, opened, Provider::Claude),
        (&other, beside, Provider::Codex),
    ] {
        drop(app.handle_chat_ui(read(agent)));
        assert_eq!(app.workspace.focused(), Some(chat));
        let Some(CardRuntime::Chat(draft)) = app.cards.get(&chat) else {
            panic!("a chat");
        };
        assert_eq!(draft.session.launch.provider, provider);
    }
    assert_eq!(app.cards.len(), cards + 1);
}

/// An agent in a terminal that finished, whose console was put away and whose
/// pane isn't loaded, has done what it was asked: no press offers its prompt.
#[test]
fn a_finished_terminal_agent_opens_no_prompt() {
    use crate::agent_execution::{Agent, HostedSession, State, Surface};
    let (mut app, target, _handle) = mounted_chat(&[]);
    let mut agent = Agent::fixture_placed_in(crate::model::ChannelId::new());
    let CardKind::Terminal(console) = crate::app::tests::terminal_card_state().kind else {
        unreachable!()
    };
    agent.spec.surface = Surface::Terminal;
    let session = console.id;
    agent.session = Some(HostedSession::Terminal(console));
    app.workspace_model.agents.push(agent.clone());
    let mut child = started("Builder", State::Succeeded, false, 1_000, Some(2_000));
    child.agent = agent.id;
    child.session = Some(session);
    assert!(!may_never_have_run(&child));
    let runtime = app.chat_runtime_mut(target).unwrap();
    with_started(runtime, vec![child.clone()]);
    let rows = row_names(runtime);
    let (_, name) = rows
        .iter()
        .find(|(id, _)| *id == started_control(&child))
        .expect("its row is a control");
    assert!(name.ends_with(", opens its pane"), "{name}");

    let cards = app.cards.len();
    drop(app.handle_chat_ui(Action::OpenStartedAgent(target, agent.id)));
    drop(app.handle_chat_ui(Action::OpenAgent(agent.id.to_string())));
    assert_eq!(app.cards.len(), cards, "no chat is opened");
}

/// A new listing of the agents the conversation started is read once,
/// like a new publication.
#[test]
fn a_new_listing_of_started_agents_is_read_once() {
    use crate::agent_execution::State;
    let (mut runtime, _handle) = runtime_with(vec![child("sub", Running, false)]);
    let builds = |runtime: &Runtime| runtime.agents_memo.borrow().builds;
    drop(runtime.agents_count());
    let before = builds(&runtime);
    with_started(
        &mut runtime,
        vec![started("Builder", State::Failed, false, 3_000, Some(4_000))],
    );
    drop(runtime.agents_count());
    drop(runtime.agents_view(&|_| false));
    assert_eq!(builds(&runtime), before + 1);
    assert_eq!(
        runtime.agents_count(),
        Some((1, true, "1 agent running, 1 needs attention".to_owned()))
    );
}

/// #8247: Stop on the subagent bar carries an accessible description saying
/// that the main conversation and its other subagents carry on.
#[test]
fn subagent_bar_stop_button_describes_that_conversation_carries_on() {
    use cosmic::iced::advanced::{Layout, layout, widget::Tree};
    let (mut runtime, _handle) = runtime_with(vec![named("scout", "Scout", Running, false)]);
    Arc::make_mut(&mut runtime.snapshot)
        .capabilities
        .stop_subagent = true;
    runtime.selected_subagent = Some("scout".into());
    let renderer = crate::app::tests::headless_renderer();
    let mut element = runtime
        .subagent_bar_at(700.0, true)
        .expect("subagent bar renders for selected subagent");
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(
            iced::Size::ZERO,
            iced::Size::new(700.0, design::DENSE_ROW_HEIGHT),
        ),
    );
    let accessible =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, iced::mouse::Cursor::Unavailable);
    let stop = a11y_nodes(&accessible)
        .find(|node| {
            node.node().role() == iced_accessibility::accesskit::Role::Button
                && node.node().label() == Some("Stop Scout")
        })
        .expect("Stop Scout button is exposed in accessibility tree");
    assert_eq!(
        stop.node().description(),
        Some("The chat and its other subagents carry on")
    );
}

/// A row says who the agent is first and how it stands last, as a sidebar
/// row does; one that finished well has nothing more to say.
#[test]
fn an_agents_state_ends_its_row() {
    use cosmic::iced::advanced::{Layout, layout, widget::Tree};
    fn icons(at: Layout<'_>, found: &mut Vec<iced::Rectangle>) {
        let bounds = at.bounds();
        let size = f32::from(design::ROW_ICON_SIZE);
        if at.children().next().is_none() && bounds.size() == iced::Size::new(size, size) {
            found.push(bounds);
        }
        at.children().for_each(|child| icons(child, found));
    }
    const WIDTH: f32 = 320.0;
    for (status, marked) in [(Running, true), (Failed, true), (Succeeded, false)] {
        let (runtime, _handle) = runtime_with(vec![named("scout", "Scout", status, false)]);
        let renderer = crate::app::tests::headless_renderer();
        let mut element = runtime.agent_row(&runtime.snapshot.subagents[0], true);
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(WIDTH, 40.0)),
        );
        let mut found = Vec::new();
        icons(Layout::new(&node), &mut found);
        assert_eq!(found.len(), usize::from(marked), "{status:?}: {found:?}");
        for icon in found {
            assert!(icon.x > WIDTH - 40.0, "{status:?}: {icon:?}");
        }
    }
}

/// #8247: a running subagent blocked by a usage limit is treated as waiting
/// (warning colour, usage-limit icon instead of a spinner), and a running
/// subagent's bar state matches the transcript's own activity words.
#[test]
fn subagent_bar_limit_is_waiting_and_activity_matches_transcript() {
    let mut limited = named("limited", "Scout", Running, false);
    limited.detail = "You've hit your limit · resets 3pm (UTC)".into();
    let mut responding = named("responding", "Responder", Running, false);
    responding.items.push(Arc::new(chat::Item {
        id: "reply".into(),
        role: chat::Role::Assistant,
        content: ItemContent::Text {
            text: "Writing the summary".into(),
            thinking: false,
            phase: chat::Phase::default(),
        },
        started_at: None,
        at: None,
    }));
    let (runtime, _handle) = runtime_with(vec![limited, responding]);
    let limited = &runtime.snapshot.subagents[0];
    assert_eq!(
        child_icon(limited, runtime.session.launch.provider),
        Icon::UsageLimit
    );
    let (state, asks) = runtime.subagent_state(limited);
    assert!(asks, "usage limit must be treated as waiting: {state}");
    assert!(
        state.to_ascii_lowercase().contains("limit"),
        "expected usage-limit summary, got: {state}"
    );

    let responding = &runtime.snapshot.subagents[1];
    assert_eq!(
        runtime.subagent_state(responding),
        ("Responding".to_owned(), false)
    );
}

/// #8247: a main-conversation approval card shown above the subagent bar
/// labels itself as belonging to the main conversation, while the normal
/// transcript surface does not repeat that label.
#[test]
fn approval_card_above_subagent_bar_labels_main_conversation_ownership() {
    use cosmic::iced::advanced::{Layout, layout, widget::Tree};
    let (runtime, _handle) = runtime_with(vec![named("scout", "Scout", Running, false)]);
    let request = chat::Request {
        kind: chat::RequestKind::Approval,
        id: "req-1".into(),
        title: "Allow running git status?".into(),
        description: "git status".into(),
        fields: Vec::new(),
        actions: Vec::new(),
        subject: None,
    };
    let answers = view::Answers::default();
    let texts_for = |surface: view::RequestSurface| -> Vec<String> {
        let renderer = crate::app::tests::headless_renderer();
        let answer_context = runtime.answer_context();
        let mut element = view::RequestCard {
            surface,
            ..view::RequestCard::new(runtime.target, answer_context, &request, &answers)
        }
        .view();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 400.0)),
        );
        let accessible = element.as_widget().a11y_nodes(
            Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        a11y_nodes(&accessible)
            .filter_map(|node| node.node().label().map(str::to_owned))
            .collect()
    };
    let over_subagent = texts_for(view::RequestSurface::TranscriptOverSubagent);
    assert!(
        over_subagent.iter().any(|text| text == "Main chat"),
        "expected ownership label above subagent bar: {over_subagent:?}"
    );
    let main_transcript = texts_for(view::RequestSurface::Transcript);
    assert!(
        !main_transcript.iter().any(|text| text == "Main chat"),
        "normal transcript card should not repeat main-conversation label: {main_transcript:?}"
    );
}

/// A long name fades where its row runs short, and the number that tells
/// the agent from its namesakes stays whole beside it.
#[test]
fn a_long_name_fades_before_its_number() {
    use cosmic::iced::advanced::{Layout, layout, widget::Tree};
    let renderer = crate::app::tests::headless_renderer();
    let room = 120.0;
    let name = "A very long agent name that runs well past its row";
    for ordinal in [2, 12] {
        let mut element = numbered_name(crate::ui_controls::fade_text, name.into(), ordinal);
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(
                cosmic::iced::Size::ZERO,
                cosmic::iced::Size::new(room, 100.0),
            ),
        );
        let mut parts = Layout::new(&node).children();
        let (lead, number) = (
            parts.next().unwrap().bounds(),
            parts.next().unwrap().bounds(),
        );
        assert!(number.width > 0.0, "{ordinal}: {number:?}");
        assert!(
            number.x + number.width <= room + 0.5,
            "{ordinal}: {number:?}"
        );
        assert!(
            lead.x + lead.width <= number.x,
            "{ordinal}: {lead:?} {number:?}"
        );
    }
}

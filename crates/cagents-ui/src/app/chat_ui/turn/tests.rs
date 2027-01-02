use super::*;
use crate::chat::{ChangeKind, CommandAction, FileChange};

fn text(id: &str, role: Role, phase: Phase, thinking: bool) -> Item {
    Item {
        id: id.into(),
        role,
        content: ItemContent::Text {
            text: "body".into(),
            thinking,
            phase,
        },
        started_at: None,
        at: None,
    }
}

fn command(id: &str, status: ToolStatus) -> Item {
    Item {
        id: id.into(),
        role: Role::Assistant,
        content: ItemContent::Command {
            label: String::new(),
            command: "cargo check".into(),
            working_directory: "/tmp".into(),
            action: CommandAction::Run,
            status,
            exit_code: None,
            duration_ms: None,
            output: String::new(),
        },
        started_at: None,
        at: None,
    }
}

fn stamped(item: Item, at: u64) -> Item {
    Item {
        started_at: None,
        at: Some(at),
        ..item
    }
}

fn slots(turn: &Turn) -> Vec<(usize, Slot)> {
    turn.prose.iter().map(|p| (p.index, p.slot)).collect()
}

fn steps(turn: &Turn) -> Vec<usize> {
    turn.steps.iter().map(|p| p.index).collect()
}

/// Nothing here coordinates with other agents.
fn plain(_: &Item) -> Option<&'static Coordinated> {
    None
}

/// No question was pending, which is the ordinary case.
fn unasked() -> HashSet<String> {
    HashSet::new()
}

/// A subagent's report prompts the work that follows it the way the
/// reader's own message does, so that work is attributed to it rather
/// than to whatever ran before it landed.
#[test]
fn prose_appends_reuse_structure_but_placement_and_status_changes_do_not() {
    use std::sync::Arc;
    let initial = vec![Arc::new(text(
        "answer",
        Role::Assistant,
        Phase::Final,
        false,
    ))];
    let mut appended = initial[0].as_ref().clone();
    let ItemContent::Text { text, .. } = &mut appended.content else {
        unreachable!()
    };
    text.push_str(" continued words");
    assert!(same_structure(&initial, &[Arc::new(appended.clone())]));
    appended.at = Some(42);
    assert!(!same_structure(&initial, &[Arc::new(appended.clone())]));
    appended.at = initial[0].at;
    let ItemContent::Text { thinking, .. } = &mut appended.content else {
        unreachable!()
    };
    *thinking = true;
    assert!(!same_structure(&initial, &[Arc::new(appended.clone())]));
    let ItemContent::Text { text, thinking, .. } = &mut appended.content else {
        unreachable!()
    };
    *thinking = false;
    text.clear();
    assert!(!same_structure(&initial, &[Arc::new(appended)]));
    let running = vec![Arc::new(command("step", ToolStatus::Running))];
    let resolved = vec![Arc::new(command("step", ToolStatus::Succeeded))];
    assert!(!same_structure(&running, &resolved));
    assert!(same_structure(&running, &running));
}

/// A command started in the background, described as `label`.
fn launched(id: &str, ran: &str, described: &str, status: ToolStatus) -> Item {
    let mut item = command(id, status);
    let ItemContent::Command { command, label, .. } = &mut item.content else {
        unreachable!()
    };
    *command = ran.into();
    *label = described.into();
    item
}

/// A command row that ended with `code`.
fn exited(mut item: Item, code: i32) -> Item {
    let ItemContent::Command { exit_code, .. } = &mut item.content else {
        unreachable!()
    };
    *exit_code = Some(code);
    item
}

/// The chat host's notice that a background command ended.
fn ended(id: &str, summary: &str, body: &str) -> Item {
    Item {
        id: id.into(),
        role: Role::User,
        content: ItemContent::Delivery {
            kind: chat::DeliveryKind::Notice,
            from: String::new(),
            sender: "b1".into(),
            summary: summary.into(),
            body: body.into(),
        },
        started_at: None,
        at: None,
    }
}

/// The reported transcript: two commands, one of them in the background,
/// its notice twice, four more commands and the answer. The notices
/// split one stretch of work into "Ran 2 commands", two rows repeating
/// the background command's description, and "Ran 4 commands".
#[test]
fn a_background_commands_notice_during_work_leaves_its_group_whole() {
    let tests = "cargo test -p device --test load --test inspector";
    let described = "Run device load and inspector tests";
    let heading = format!("{described} · finished");
    let mut items = vec![
        text("u1", Role::User, Phase::Final, false),
        command("c1", ToolStatus::Succeeded),
        launched("bg", tests, described, ToolStatus::Succeeded),
        ended("live-notice", &heading, tests),
        ended("recorded-notice", &heading, tests),
    ];
    for at in 0..4 {
        items.push(command(&format!("more{at}"), ToolStatus::Succeeded));
    }
    items.push(text("a1", Role::Assistant, Phase::Final, false));
    let turns = group(&items, &unasked(), plain);
    assert_eq!(turns.len(), 1, "{turns:#?}");
    assert_eq!(turns[0].prompt, [0]);
    assert_eq!(steps(&turns[0]), [1, 2, 5, 6, 7, 8]);
    assert_eq!(slots(&turns[0]), [(9, Slot::Prose)]);

    // A notice the chat host could not match to a description names the
    // command by what its summary quoted, the description or the command.
    for body in [described, tests] {
        items[3] = ended("live-notice", "Background command finished", body);
        items[4] = ended("recorded-notice", "Background command finished", body);
        let turns = group(&items, &unasked(), plain);
        assert_eq!(turns.len(), 1, "{body}: {turns:#?}");
        assert_eq!(steps(&turns[0]), [1, 2, 5, 6, 7, 8], "{body}");
    }

    // A failure the row shows, down to its exit code.
    let heading = format!("{described} · failed (exit 2)");
    items[2] = exited(launched("bg", tests, described, ToolStatus::Failed), 2);
    items[3] = ended("live-notice", &heading, tests);
    items[4] = ended("recorded-notice", &heading, tests);
    let turns = group(&items, &unasked(), plain);
    assert_eq!(turns.len(), 1, "{turns:#?}");
    assert_eq!(steps(&turns[0]), [1, 2, 5, 6, 7, 8]);
}

/// A notice still stands where the launch's row does not already show how
/// it ended nearby, or where it is what the agent resumed for.
#[test]
fn a_command_notice_still_stands_where_it_says_something_new() {
    let tests = "cargo test";
    let notice = || ended("notice", "Run tests · failed (exit 2)", tests);
    let opens_group = |items: &[Item], case: &str| {
        let at = items.iter().position(|item| item.id == "notice").unwrap();
        let turns = group(items, &unasked(), plain);
        assert!(
            turns.iter().any(|turn| turn.prompt.contains(&at)),
            "{case}: {turns:#?}"
        );
    };
    // The agent ended its turn waiting; the notice resumed it.
    opens_group(
        &[
            text("u1", Role::User, Phase::Final, false),
            exited(launched("bg", tests, "Run tests", ToolStatus::Failed), 2),
            text("a1", Role::Assistant, Phase::Final, false),
            notice(),
            command("c1", ToolStatus::Succeeded),
        ],
        "after the agent spoke",
    );
    // The launch's row still says it runs.
    opens_group(
        &[
            text("u1", Role::User, Phase::Final, false),
            launched("bg", tests, "Run tests", ToolStatus::Running),
            notice(),
            command("c1", ToolStatus::Succeeded),
        ],
        "launch not settled",
    );
    // The launch answered an earlier message, far above.
    opens_group(
        &[
            text("u1", Role::User, Phase::Final, false),
            exited(launched("bg", tests, "Run tests", ToolStatus::Failed), 2),
            text("a1", Role::Assistant, Phase::Final, false),
            text("u2", Role::User, Phase::Final, false),
            command("c1", ToolStatus::Succeeded),
            notice(),
            command("c2", ToolStatus::Succeeded),
        ],
        "launched before the reader's latest message",
    );
    // Another command's notice.
    opens_group(
        &[
            text("u1", Role::User, Phase::Final, false),
            exited(
                launched("bg", "make docs", "Build docs", ToolStatus::Failed),
                2,
            ),
            notice(),
            command("c1", ToolStatus::Succeeded),
        ],
        "a different command",
    );
    // The row ended some other way, or with no outcome to show.
    for (status, code) in [
        (ToolStatus::Ended, None),
        (ToolStatus::Stopped, None),
        (ToolStatus::Failed, None),
        (ToolStatus::Failed, Some(1)),
        (ToolStatus::Succeeded, Some(0)),
    ] {
        let mut launch = launched("bg", tests, "Run tests", status);
        if let Some(code) = code {
            launch = exited(launch, code);
        }
        opens_group(
            &[
                text("u1", Role::User, Phase::Final, false),
                launch,
                notice(),
                command("c1", ToolStatus::Succeeded),
            ],
            &format!("the row says {status:?} {code:?}"),
        );
    }
    // The same command started again, and still running: the notice is
    // taken to be about the latest launch.
    opens_group(
        &[
            text("u1", Role::User, Phase::Final, false),
            exited(launched("bg1", tests, "Run tests", ToolStatus::Failed), 2),
            launched("bg2", tests, "Run tests", ToolStatus::Running),
            notice(),
            command("c1", ToolStatus::Succeeded),
        ],
        "a later launch still running",
    );
    // Launched for the same message, but before the agent last spoke:
    // its row is in a group further up.
    opens_group(
        &[
            text("u1", Role::User, Phase::Final, false),
            exited(launched("bg", tests, "Run tests", ToolStatus::Failed), 2),
            text("a1", Role::Assistant, Phase::Final, false),
            command("c1", ToolStatus::Succeeded),
            notice(),
            command("c2", ToolStatus::Succeeded),
        ],
        "launched in an earlier group",
    );
    // The agent asked the reader something after it.
    let items = [
        text("u1", Role::User, Phase::Final, false),
        exited(launched("bg", tests, "Run tests", ToolStatus::Failed), 2),
        notice(),
    ];
    let at = items.len() - 1;
    let asked = HashSet::from(["notice".to_owned()]);
    let turns = group(&items, &asked, plain);
    assert!(
        turns.iter().any(|turn| turn.prompt.contains(&at)),
        "asked after: {turns:#?}"
    );
}

#[test]
fn a_delivery_opens_the_group_of_the_work_it_prompted() {
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        text("a1", Role::Assistant, Phase::Final, false),
        Item {
            id: "report".into(),
            role: Role::User,
            content: ItemContent::Delivery {
                kind: chat::DeliveryKind::Report,
                from: "general-purpose".into(),
                sender: "a1b2c3d4e5".into(),
                summary: String::new(),
                body: "Done".into(),
            },
            started_at: None,
            at: None,
        },
        command("c1", ToolStatus::Succeeded),
        text("a2", Role::Assistant, Phase::Final, false),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[1].prompt, vec![2]);
    assert_eq!(steps(&turns[1]), vec![3]);
    assert_eq!(slots(&turns[1]), vec![(4, Slot::Prose)]);
}

#[test]
fn a_user_message_opens_a_group_and_the_work_it_caused_joins_it() {
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        command("c1", ToolStatus::Succeeded),
        text("a1", Role::Assistant, Phase::Commentary, false),
        text("r1", Role::Assistant, Phase::Final, true),
        text("a2", Role::Assistant, Phase::Final, false),
        text("u2", Role::User, Phase::Final, false),
        command("c2", ToolStatus::Running),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(
        turns.len(),
        2,
        "the answer closes the first group and the next message opens one"
    );
    assert_eq!(turns[0].prompt, [0]);
    assert_eq!(steps(&turns[0]), [1], "a command is a step");
    assert_eq!(
        slots(&turns[0]),
        [(2, Slot::Commentary), (3, Slot::Thinking), (4, Slot::Prose)],
        "narration, reasoning and the answer each have their own treatment"
    );
    assert!(!turns[0].running);
    assert_eq!(turns[1].prompt, [5]);
    assert_eq!(steps(&turns[1]), [6]);
    assert!(turns[1].running, "a running step marks its own group live");
}

#[test]
fn agent_speech_closes_a_group_so_later_work_is_not_attributed_to_the_prompt() {
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        command("c1", ToolStatus::Succeeded),
        text("a1", Role::Assistant, Phase::Final, false),
        command("c2", ToolStatus::Succeeded),
        command("c3", ToolStatus::Succeeded),
        text("a2", Role::Assistant, Phase::Final, false),
        text("a3", Role::Assistant, Phase::Final, false),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(turns.len(), 2, "what the agent said in between splits them");
    assert_eq!(steps(&turns[0]), [1]);
    assert_eq!(slots(&turns[0]), [(2, Slot::Prose)]);
    assert!(
        turns[1].prompt.is_empty(),
        "work the agent started on its own has no prompt to invent"
    );
    assert_eq!(
        steps(&turns[1]),
        [3, 4],
        "the steps after the answer belong to the group that follows it"
    );
    assert_eq!(
        slots(&turns[1]),
        [(5, Slot::Prose), (6, Slot::Prose)],
        "one answer arriving as two items is still one answer"
    );
    assert_eq!(
        turns[1].key, "c2",
        "a group is keyed by the item that started it"
    );
}

#[test]
fn a_question_closes_the_group_so_the_answer_starts_new_work() {
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        command("c1", ToolStatus::Succeeded),
        command("c2", ToolStatus::Succeeded),
    ];
    let asked = HashSet::from(["c1".to_owned()]);
    let turns = group(&items, &asked, plain);
    assert_eq!(
        turns.len(),
        2,
        "being asked something ends the stretch of work that asked"
    );
    assert_eq!(steps(&turns[0]), [1]);
    assert_eq!(steps(&turns[1]), [2]);
    assert_eq!(
        group(&items, &unasked(), plain).len(),
        1,
        "with no question pending the same items are one stretch of work"
    );
}

#[test]
fn every_part_of_one_user_message_shares_the_group_its_activity_belongs_to() {
    let items = vec![
        text("u1/input/0", Role::User, Phase::Final, false),
        Item {
            id: "u1/input/1".into(),
            role: Role::User,
            content: ItemContent::Image {
                path: "/home/reader/diagram.png".into(),
                description: "User attachment".into(),
                reference: None,
                steered: false,
            },
            started_at: None,
            at: None,
        },
        command("c1", ToolStatus::Succeeded),
        text("a1", Role::Assistant, Phase::Final, false),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(
        turns.len(),
        1,
        "a prompt and its attachment are one message, not two groups"
    );
    assert_eq!(turns[0].prompt, [0, 1]);
    assert_eq!(
        steps(&turns[0]),
        [2],
        "the work stays attached to the message that caused it"
    );
    assert_eq!(turns[0].prose.len(), 1);
}

#[test]
fn a_group_claims_no_outcome_until_a_step_reports_one() {
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        text("r1", Role::Assistant, Phase::Final, true),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(
        turns[0].glyph(),
        None,
        "reasoning carries no status, so nothing may claim success yet"
    );
    assert_eq!(
        turns[0].summary, "",
        "a group that did no work has no strip to caption"
    );
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        command("c1", ToolStatus::Failed),
        command("c2", ToolStatus::Running),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(
        turns[0].glyph(),
        Some(ToolStatus::Running.into()),
        "a live group reports that it is live; the step that failed says so on its own row"
    );
    assert_eq!(
        turns[0].summary, "Ran 1 command, running 1",
        "still working outranks how the finished steps went and reflects live status"
    );
}

#[test]
fn running_step_groups_use_present_tense_for_in_flight_work() {
    let read_file = |id: &str, path: &str, status: ToolStatus| Item {
        id: id.into(),
        role: Role::Assistant,
        content: ItemContent::Command {
            label: path.into(),
            command: format!("cat {path}"),
            working_directory: "/tmp".into(),
            action: CommandAction::Read,
            status,
            exit_code: None,
            duration_ms: None,
            output: String::new(),
        },
        started_at: None,
        at: None,
    };

    let all_running = vec![
        text("u1", Role::User, Phase::Final, false),
        command("c1", ToolStatus::Running),
        command("c2", ToolStatus::Running),
    ];
    let turns = group(&all_running, &unasked(), plain);
    assert_eq!(turns[0].glyph(), Some(ToolStatus::Running.into()));
    assert_eq!(turns[0].summary, "Running 2 commands");

    let mixed_commands = vec![
        text("u1", Role::User, Phase::Final, false),
        command("c1", ToolStatus::Succeeded),
        command("c2", ToolStatus::Running),
    ];
    let turns = group(&mixed_commands, &unasked(), plain);
    assert_eq!(turns[0].summary, "Ran 1 command, running 1");

    let mixed_kinds = vec![
        text("u1", Role::User, Phase::Final, false),
        read_file("r1", "src/lib.rs", ToolStatus::Succeeded),
        command("c1", ToolStatus::Running),
    ];
    let turns = group(&mixed_kinds, &unasked(), plain);
    assert_eq!(turns[0].summary, "Running a command, read a file");

    let running_reads = vec![
        text("u1", Role::User, Phase::Final, false),
        read_file("r1", "src/a.rs", ToolStatus::Running),
        read_file("r2", "src/b.rs", ToolStatus::Running),
    ];
    let turns = group(&running_reads, &unasked(), plain);
    assert_eq!(turns[0].summary, "Reading 2 files");

    let mixed_reads = vec![
        text("u1", Role::User, Phase::Final, false),
        read_file("r1", "src/a.rs", ToolStatus::Succeeded),
        read_file("r2", "src/b.rs", ToolStatus::Running),
    ];
    let turns = group(&mixed_reads, &unasked(), plain);
    assert_eq!(turns[0].summary, "Read 1 file, reading 1");
}

#[test]
fn a_collapsed_group_keeps_earlier_failures_visible_after_later_success() {
    for items in [
        vec![
            text("u1", Role::User, Phase::Final, false),
            command("c1", ToolStatus::Failed),
            command("c2", ToolStatus::Succeeded),
        ],
        vec![
            text("u1", Role::User, Phase::Final, false),
            command("c1", ToolStatus::Succeeded),
            command("c2", ToolStatus::Failed),
        ],
    ] {
        let turns = group(&items, &unasked(), plain);
        assert_eq!(
            turns[0].outcome,
            Some(ToolStatus::Failed),
            "later success must not hide a failed command in a collapsed group"
        );
        assert_eq!(turns[0].summary, "Ran 2 commands · 1 failed");
        assert_eq!(
            turns[0].glyph(),
            Some(Status::PartlyFailed),
            "one failure beside a success is marked as partial, not as the whole group failing"
        );
    }
}

#[test]
fn a_collapsed_group_counts_how_many_of_its_steps_failed() {
    let summary_and_glyph = |statuses: &[ToolStatus]| {
        let mut items = vec![text("u1", Role::User, Phase::Final, false)];
        items.extend(
            statuses
                .iter()
                .enumerate()
                .map(|(index, status)| command(&format!("c{index}"), *status)),
        );
        let turns = group(&items, &unasked(), plain);
        (turns[0].summary.clone(), turns[0].glyph())
    };
    use ToolStatus::{Failed, Succeeded};
    assert_eq!(
        summary_and_glyph(&[Failed, Succeeded, Failed]),
        (
            "Ran 3 commands · 2 failed".to_owned(),
            Some(Status::PartlyFailed)
        )
    );
    assert_eq!(
        summary_and_glyph(&[Failed, Failed]),
        (
            "Ran 2 commands · all failed".to_owned(),
            Some(Failed.into())
        ),
        "where every step failed the group keeps the full error mark"
    );
    assert_eq!(
        summary_and_glyph(&[Failed, Failed, Failed]),
        (
            "Ran 3 commands · all failed".to_owned(),
            Some(Failed.into())
        )
    );
    assert_eq!(
        summary_and_glyph(&[Succeeded, Succeeded]),
        ("Ran 2 commands".to_owned(), Some(Succeeded.into())),
        "a group in which everything worked is unchanged"
    );
    assert_eq!(
        summary_and_glyph(&[Failed]),
        ("Ran cargo check".to_owned(), Some(Failed.into())),
        "a lone step's failure is its mark's alone"
    );
}

#[test]
fn failures_are_counted_alike_across_every_kind_of_step() {
    let edit = |id: &str, path: &str, status: ToolStatus| Item {
        id: id.into(),
        role: Role::Assistant,
        content: ItemContent::Changes {
            changes: vec![FileChange {
                lines: crate::chat::LineOrigin::File,
                path: path.into(),
                kind: ChangeKind::Updated,
                diff: String::new(),
                patch_too_large: false,
            }],
            status,
        },
        started_at: None,
        at: None,
    };
    let read = |id: &str, status: ToolStatus| {
        let mut item = command(id, status);
        if let ItemContent::Command { action, label, .. } = &mut item.content {
            *action = CommandAction::Read;
            *label = "src/app.rs".into();
        }
        item
    };
    let tool = |id: &str, status: ToolStatus| Item {
        id: id.into(),
        role: Role::Assistant,
        content: ItemContent::Tool {
            name: "mcp__linear__get_issue".into(),
            input: String::new(),
            output: String::new(),
            status,
        },
        started_at: None,
        at: None,
    };
    let summary_and_glyph = |steps: Vec<Item>| {
        let mut items = vec![text("u1", Role::User, Phase::Final, false)];
        items.extend(steps);
        let turns = group(&items, &unasked(), plain);
        (turns[0].summary.clone(), turns[0].glyph())
    };
    use ToolStatus::{Failed, Succeeded};
    assert_eq!(
        summary_and_glyph(vec![
            edit("e1", "a.rs", Failed),
            edit("e2", "b.rs", Succeeded),
        ]),
        (
            "Edited 2 files · 1 failed".to_owned(),
            Some(Status::PartlyFailed)
        )
    );
    // A failed edit retried on the same file is two edits to one file,
    // so the count of failures lines up with what the line counted.
    assert_eq!(
        summary_and_glyph(vec![
            edit("e1", "a.rs", Failed),
            edit("e2", "a.rs", Succeeded),
        ]),
        (
            "Made 2 edits to a file · 1 failed".to_owned(),
            Some(Status::PartlyFailed)
        )
    );
    assert_eq!(
        summary_and_glyph(vec![
            edit("e1", "a.rs", Succeeded),
            edit("e2", "a.rs", Succeeded),
        ])
        .0,
        "Edited a file",
        "with nothing to count against them, edits are named by their files"
    );
    let mut patch = edit("e1", "a.rs", Failed);
    if let ItemContent::Changes { changes, .. } = &mut patch.content {
        let mut other = changes[0].clone();
        other.path = "b.rs".into();
        changes.push(other);
    }
    assert_eq!(
        summary_and_glyph(vec![patch, command("c1", Succeeded)]).0,
        "Made an edit to 2 files, ran a command · 1 failed"
    );
    // An edit that named no file is counted without one.
    let unnamed = |id: &str, status: ToolStatus| {
        let mut item = edit(id, "a.rs", status);
        if let ItemContent::Changes { changes, .. } = &mut item.content {
            changes.clear();
        }
        item
    };
    assert_eq!(
        summary_and_glyph(vec![unnamed("e1", Failed), command("c1", Succeeded)]).0,
        "Made an edit, ran a command · 1 failed"
    );
    assert_eq!(
        summary_and_glyph(vec![unnamed("e1", Failed), unnamed("e2", Succeeded)]).0,
        "Made 2 edits · 1 failed"
    );
    assert_eq!(
        summary_and_glyph(vec![read("r1", Failed), read("r2", Failed)]),
        ("Read 2 files · all failed".to_owned(), Some(Failed.into()))
    );
    assert_eq!(
        summary_and_glyph(vec![tool("t1", Succeeded), tool("t2", Failed)]),
        (
            "Used 2 tools · 1 failed".to_owned(),
            Some(Status::PartlyFailed)
        )
    );
    assert_eq!(
        summary_and_glyph(vec![
            // Before the edit, as a command after it opens its own group.
            command("c1", Failed),
            edit("e1", "a.rs", Succeeded),
            read("r1", Succeeded),
            tool("t1", Failed),
        ]),
        (
            "Edited a file, ran a command, read a file, used a tool · 2 failed".to_owned(),
            Some(Status::PartlyFailed)
        ),
        "mixed kinds of step are counted together, after the line that names them"
    );
    assert_eq!(
        summary_and_glyph(vec![edit("e1", "a.rs", Failed), command("c1", Failed)]),
        (
            "Edited a file, ran a command · all failed".to_owned(),
            Some(Failed.into())
        )
    );
}

#[test]
fn a_collapsed_group_counts_refusals_and_keeps_one_before_later_success() {
    let summary_and_glyph = |statuses: &[ToolStatus]| {
        let mut items = vec![text("u1", Role::User, Phase::Final, false)];
        items.extend(
            statuses
                .iter()
                .enumerate()
                .map(|(index, status)| command(&format!("c{index}"), *status)),
        );
        let turns = group(&items, &unasked(), plain);
        (turns[0].summary.clone(), turns[0].glyph())
    };
    let summary = |statuses: &[ToolStatus]| summary_and_glyph(statuses).0;
    use ToolStatus::{Denied, Failed, Succeeded};
    for statuses in [[Denied, Succeeded], [Succeeded, Denied]] {
        assert_eq!(
            summary_and_glyph(&statuses),
            ("Ran 2 commands · 1 denied".to_owned(), Some(Denied.into())),
            "later success must not hide a refused step, in words or in its mark"
        );
    }
    // None of them ran.
    assert_eq!(
        summary(&[Denied, Denied]),
        "Tried to run 2 commands · all denied"
    );
    assert_eq!(
        summary_and_glyph(&[Failed, Denied, Succeeded]),
        (
            "Ran 3 commands · 1 failed, 1 denied".to_owned(),
            Some(Status::PartlyFailed)
        )
    );
    assert_eq!(
        summary_and_glyph(&[Failed, Denied]),
        (
            "Ran 2 commands · 1 failed, 1 denied".to_owned(),
            Some(Failed.into())
        ),
        "where nothing went through, the group keeps the full error mark"
    );
    assert_eq!(summary(&[Denied]), "Tried to run cargo check");
}

#[test]
fn a_counted_refusal_keeps_how_its_group_ended() {
    let summary_and_glyph = |statuses: &[ToolStatus]| {
        let mut items = vec![text("u1", Role::User, Phase::Final, false)];
        items.extend(
            statuses
                .iter()
                .enumerate()
                .map(|(index, status)| command(&format!("c{index}"), *status)),
        );
        let turns = group(&items, &unasked(), plain);
        (turns[0].summary.clone(), turns[0].glyph())
    };
    use ToolStatus::{Denied, Ended, Stopped, Waiting};
    assert_eq!(
        summary_and_glyph(&[Denied, Waiting]),
        ("Ran 2 commands · 1 denied".to_owned(), Some(Waiting.into())),
        "work still waiting on the background says so by its mark, once"
    );
    assert_eq!(
        summary_and_glyph(&[Denied, Stopped]),
        (
            "Ran 2 commands · 1 denied · stopped".to_owned(),
            Some(Denied.into())
        ),
        "a stop after a refusal is still said, and the refusal keeps its mark"
    );
    assert_eq!(
        summary_and_glyph(&[Denied, Ended]),
        (
            "Ran 2 commands · 1 denied · ended".to_owned(),
            Some(Denied.into())
        )
    );
}

#[test]
fn a_card_reports_its_own_outcome_and_not_the_strip_beside_it() {
    use crate::chat::coordination::{Act, Coordination, Kind, Outbound, OutboundKind, Text};
    let reading = |kind| {
        Coordinated::new(Coordination {
            kind,
            outcome: Default::default(),
            subagents: Vec::new(),
            cli: true,
            sequence: None,
        })
    };
    let lookup = reading(Kind::Act(Act::Whoami));
    let message = reading(Kind::Message(Outbound {
        kind: OutboundKind::Send,
        to: "db8a852c".into(),
        body: Text::Inline("hello".into()),
        summary: String::new(),
        waits: false,
    }));
    let coordinated = |item: &Item| match item.id.as_str() {
        "whoami" => Some(&lookup),
        "send" => Some(&message),
        _ => None,
    };
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        command("whoami", ToolStatus::Succeeded),
        command("send", ToolStatus::Failed),
    ];
    let turns = group(&items, &unasked(), coordinated);
    assert_eq!(steps(&turns[0]), [1]);
    assert_eq!(slots(&turns[0]), [(2, Slot::Card)]);
    assert_eq!(
        turns[0].summary, "Looked up this session",
        "the refused message says so on its card; the lookup went fine"
    );
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        command("whoami", ToolStatus::Succeeded),
        command("send", ToolStatus::Running),
    ];
    let turns = group(&items, &unasked(), coordinated);
    assert_eq!(
        turns[0].glyph(),
        Some(ToolStatus::Running.into()),
        "waiting on a card's answer is still work in progress"
    );
}

#[test]
fn a_group_is_measured_from_its_first_item_to_its_last() {
    let items = vec![
        stamped(text("u1", Role::User, Phase::Final, false), 1_000),
        stamped(command("c1", ToolStatus::Succeeded), 1_500),
        stamped(text("a1", Role::Assistant, Phase::Final, false), 3_500),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(
        turns[0].working_for(9_000),
        Some(2_500),
        "a finished group is measured by its own span, not against now"
    );
    let items = vec![
        stamped(text("u1", Role::User, Phase::Final, false), 1_000),
        stamped(command("c1", ToolStatus::Running), 1_200),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(
        turns[0].working_for(9_000),
        Some(8_000),
        "a running group counts up to now"
    );
    let undated = vec![text("u1", Role::User, Phase::Final, false)];
    assert_eq!(
        group(&undated, &unasked(), plain)[0].working_for(9_000),
        None,
        "a transcript stored without stamps reports no duration at all"
    );
    // A resumed session's history reaches the store unstamped, so a group
    // that mixes it with live work reports the part it can account for.
    let mixed = vec![
        text("u1", Role::User, Phase::Final, false),
        stamped(command("c1", ToolStatus::Succeeded), 2_000),
        stamped(text("a1", Role::Assistant, Phase::Final, false), 2_600),
    ];
    assert_eq!(
        group(&mixed, &unasked(), plain)[0].working_for(9_000),
        Some(600)
    );
}

#[test]
fn finished_group_includes_late_updates_to_earlier_items() {
    let mut tool = command("c1", ToolStatus::Succeeded);
    tool.started_at = Some(1_000);
    tool.at = Some(5_000);
    let mut reasoning = text("r1", Role::Assistant, Phase::Final, true);
    reasoning.started_at = Some(2_000);
    reasoning.at = Some(3_000);
    let turns = group(&[tool, reasoning], &unasked(), plain);
    assert_eq!(turns[0].working_for(9_000), Some(4_000));
}

#[test]
fn streamed_tool_duration_keeps_its_first_observation() {
    let mut tool = command("c1", ToolStatus::Running);
    tool.started_at = Some(1_000);
    tool.at = Some(5_950);
    let first = group(&[tool.clone()], &unasked(), plain);
    assert_eq!(first[0].working_for(6_000), Some(5_000));
    assert_eq!(first[0].duration_label(6_000).as_deref(), Some("5s"));
    assert_eq!(
        first[0].duration_label(6_999),
        first[0].duration_label(6_000)
    );
    assert_eq!(first[0].duration_label(7_000).as_deref(), Some("6s"));
    tool.at = Some(6_050);
    let updated = group(&[tool.clone()], &unasked(), plain);
    assert_eq!(updated[0].working_for(6_100), Some(5_100));
    if let ItemContent::Command { status, .. } = &mut tool.content {
        *status = ToolStatus::Succeeded;
    }
    let finished = group(&[tool], &unasked(), plain);
    assert_eq!(finished[0].working_for(90_000), Some(5_050));
    assert_eq!(finished[0].duration_label(90_000).as_deref(), Some("5s"));
}

#[test]
fn running_timer_handles_subsecond_and_minute_boundaries() {
    let mut tool = command("c1", ToolStatus::Running);
    tool.started_at = Some(1_000);
    tool.at = Some(1_100);
    let turns = group(&[tool], &unasked(), plain);
    // Under a second shows no time rather than "0s".
    assert_eq!(turns[0].duration_label(999), None);
    assert_eq!(turns[0].duration_label(1_999), None);
    assert_eq!(turns[0].duration_label(2_000).as_deref(), Some("1s"));
    assert_eq!(turns[0].duration_label(60_999).as_deref(), Some("59s"));
    assert_eq!(turns[0].duration_label(61_000).as_deref(), Some("1m 0s"));
}

#[test]
fn activity_before_any_user_message_forms_a_promptless_group() {
    let items = vec![
        text("a1", Role::Assistant, Phase::Final, false),
        text("u1", Role::User, Phase::Final, false),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(turns.len(), 2);
    assert!(
        turns[0].prompt.is_empty(),
        "history must not invent a prompt"
    );
    assert_eq!(slots(&turns[0]), [(0, Slot::Prose)]);
    assert_eq!(
        turns[0].key, "a1",
        "the group is keyed by the item that started it, prompt or not"
    );
    assert_eq!(turns[1].prompt, [1]);
}

/// A notice used to be dropped from the transcript and the newest one
/// pinned above it as a heading. It belongs in the conversation, reading
/// as the aside it is, between the work that preceded and followed it.
#[test]
fn a_notice_is_narration_inside_the_work_it_lands_in() {
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        command("c1", ToolStatus::Succeeded),
        text("s1", Role::System, Phase::Final, false),
        command("c2", ToolStatus::Succeeded),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(
        turns.len(),
        2,
        "later tools must not move ahead of the notice"
    );
    assert_eq!(
        slots(&turns[0]),
        [(2, Slot::Commentary)],
        "a notice recedes to the treatment narration gets"
    );
    assert_eq!(
        steps(&turns[0]),
        [1],
        "the notice is not counted as work the agent did"
    );
}

#[test]
fn reasoning_before_work_is_listed_among_its_steps() {
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        text("r1", Role::Assistant, Phase::Final, true),
        command("c1", ToolStatus::Succeeded),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(
        turns.len(),
        1,
        "the thought does not split the prompt from its work"
    );
    assert_eq!(
        turns[0].steps,
        [
            Placed {
                index: 1,
                slot: Slot::Thinking
            },
            Placed {
                index: 2,
                slot: Slot::Step
            }
        ],
        "it is listed in its own slot, where it fell"
    );
    assert!(slots(&turns[0]).is_empty());
    assert_eq!(
        turns[0].summary, "Ran cargo check",
        "and it does not count toward what the strip says was done"
    );
}

/// A long stretch of work that thinks between its commands was a column
/// of one-step rows, a thought between each: every readable thought
/// ended its group. The thoughts are part of the work.
#[test]
fn readable_thoughts_between_commands_keep_them_in_one_group() {
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        command("c1", ToolStatus::Succeeded),
        text("r1", Role::Assistant, Phase::Final, true),
        command("c2", ToolStatus::Failed),
        text("r2", Role::Assistant, Phase::Final, true),
        command("c3", ToolStatus::Succeeded),
        text("answer", Role::Assistant, Phase::Final, false),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(turns.len(), 1);
    assert_eq!(steps(&turns[0]), [1, 2, 3, 4, 5]);
    assert_eq!(turns[0].work().count(), 3);
    assert_eq!(slots(&turns[0]), [(6, Slot::Prose)]);
    assert_eq!(turns[0].summary, "Ran 3 commands · 1 failed");
}

/// A turn that was stopped, or failed, can end on a thought. It is all the
/// reader has of what the agent made of its work, so it stays in view.
#[test]
fn the_thought_a_turn_without_an_answer_ended_on_stays_beneath_its_steps() {
    let worked = || {
        vec![
            text("u1", Role::User, Phase::Final, false),
            command("c1", ToolStatus::Succeeded),
            text("r1", Role::Assistant, Phase::Final, true),
            command("c2", ToolStatus::Succeeded),
            text("r2", Role::Assistant, Phase::Final, true),
        ]
    };
    let with = |more: Vec<Item>| {
        let mut items = worked();
        items.extend(more);
        items
    };
    let said = |id: &str, role| text(id, role, Phase::Final, false);

    let one = group(&worked()[..3], &unasked(), plain);
    assert_eq!(steps(&one[0]), [1]);
    assert_eq!(slots(&one[0]), [(2, Slot::Thinking)]);

    let ended = group(&worked(), &unasked(), plain);
    assert_eq!(steps(&ended[0]), [1, 2, 3]);
    assert_eq!(slots(&ended[0]), [(4, Slot::Thinking)]);
    assert_eq!(ended[0].summary, "Ran 2 commands");

    let stopped = with(vec![said("stopped", Role::System)]);
    let stopped = group(&stopped, &unasked(), plain);
    assert_eq!(
        slots(&stopped[0]),
        [(4, Slot::Thinking), (5, Slot::Commentary)]
    );

    // It stays once the reader goes on, and nothing folds it away.
    let went_on = with(vec![said("u2", Role::User)]);
    for turns in [
        group(&went_on, &unasked(), plain),
        group(&went_on, &unasked(), Working),
    ] {
        assert_eq!(slots(&turns[0]), [(4, Slot::Thinking)]);
        assert_eq!(turns[0].fold, None);
    }

    // So it does once a helper's report sets the agent to work after a stop,
    // but not where the reply only made way for the next message.
    let mut marker = chat::stopped_notice("stop".into());
    let stopped = with(vec![marker.clone(), report("r")]);
    let stopped = group(&stopped, &unasked(), Working);
    assert_eq!(slots(&stopped[0])[0], (4, Slot::Thinking));
    assert!(chat::explain_stop(&mut marker, chat::CUT_SHORT_NOTICE));
    let cut_short = with(vec![marker, report("r")]);
    let cut_short = group(&cut_short, &unasked(), Working);
    assert_eq!(steps(&cut_short[0]), [1, 2, 3, 4]);

    // At work, answered or asked about, it is one of the steps.
    let working = group(&worked(), &unasked(), Working);
    assert_eq!(steps(&working[0]), [1, 2, 3, 4]);
    let answered = with(vec![said("answer", Role::Assistant)]);
    let answered = group(&answered, &unasked(), plain);
    assert_eq!(steps(&answered[0]), [1, 2, 3, 4]);
    let asked = group(&worked(), &HashSet::from(["r2".to_owned()]), plain);
    assert_eq!(steps(&asked[0]), [1, 2, 3, 4]);
}

/// Work that folds leaves the thought it ended on in view.
#[test]
fn a_fold_without_an_answer_keeps_the_thought_it_ended_on() {
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        command("c1", ToolStatus::Succeeded),
        text("note", Role::Assistant, Phase::Commentary, false),
        command("c2", ToolStatus::Succeeded),
        command("c3", ToolStatus::Succeeded),
        text("r1", Role::Assistant, Phase::Final, true),
        text("u2", Role::User, Phase::Final, false),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(slots(&turns[1]), [(5, Slot::Thinking)]);
    let fold = turns[1].fold.as_ref().expect("the work folds");
    assert_eq!(fold.answer, Some(0), "the thought stays in view");
}

/// Narration still hands back: the work after it is a group of its own,
/// which the thoughts that led to it open, rather than trailing the
/// words before.
#[test]
fn thoughts_after_narration_open_the_work_they_led_to() {
    for narration in [Phase::Final, Phase::Commentary] {
        let items = vec![
            text("u1", Role::User, Phase::Final, false),
            command("c1", ToolStatus::Succeeded),
            text("said", Role::Assistant, narration, false),
            text("r1", Role::Assistant, Phase::Final, true),
            command("c2", ToolStatus::Succeeded),
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(turns.len(), 2, "{narration:?}");
        assert_eq!(steps(&turns[0]), [1]);
        assert_eq!(slots(&turns[0]).len(), 1, "only the narration");
        assert_eq!(steps(&turns[1]), [3, 4], "{narration:?}");
        assert_eq!(turns[1].summary, "Ran cargo check");
    }
}

/// The time of thoughts that open the next group is that group's.
#[test]
fn thoughts_that_leave_for_the_next_group_take_their_time() {
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
        timed(
            text("said", Role::Assistant, Phase::Commentary, false),
            2_000,
            3_000,
        ),
        thought("r1", "**Weighing it**\n\nTwo ways.", 3_000, 9_000),
        timed(command("c2", ToolStatus::Succeeded), 9_000, 10_000),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(steps(&turns[1]), [3, 4]);
    assert_eq!(turns[0].working_for(u64::MAX), Some(2_000));
    assert_eq!(turns[1].working_for(u64::MAX), Some(7_000));
}

/// A thought still being written at the end is the group at work.
#[test]
fn a_thought_being_written_keeps_its_group_working() {
    struct Working;
    impl<'c> Presented<'c> for Working {
        fn coordinated(&self, _item: &Item) -> Option<&'c Coordinated> {
            None
        }
        fn working(&self) -> bool {
            true
        }
    }
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        command("c1", ToolStatus::Succeeded),
        command("c2", ToolStatus::Succeeded),
        text("r1", Role::Assistant, Phase::Final, true),
    ];
    let turns = group(&items, &unasked(), Working);
    assert_eq!(steps(&turns[0]), [1, 2, 3]);
    assert!(turns[0].running);
    assert!(!group(&items, &unasked(), plain)[0].running);
}

/// Shell commands that only read, searched or listed are counted as
/// what they did, without the `cd` that led them.
#[test]
fn shell_commands_are_counted_by_what_they_did() {
    let shell = |id: &str, line: &str| {
        let mut item = command(id, ToolStatus::Succeeded);
        let ItemContent::Command { command, .. } = &mut item.content else {
            unreachable!()
        };
        *command = line.to_owned();
        item
    };
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        shell("c1", "cd /work && sed -n '1,80p' src/a.rs"),
        shell("c2", "cat src/b.rs src/c.rs"),
        shell("c3", "rg -n TODO src"),
        shell("c4", "cd /work && cargo test"),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(turns[0].summary, "Ran a command, read 3 files, searched");
    let lone = group(&items[..2], &unasked(), plain);
    assert_eq!(lone[0].summary, "Read src/a.rs");
    let ran = group(&[items[0].clone(), items[4].clone()], &unasked(), plain);
    assert_eq!(ran[0].summary, "Ran cargo test");
}

#[test]
fn a_notice_with_no_body_is_not_rendered_at_all() {
    // Two `System` headings used to open every conversation, one of them
    // with no body whatsoever, drawn as an empty rectangle.
    let empty = Item {
        id: "s1".into(),
        role: Role::System,
        content: ItemContent::Text {
            text: "   \n".into(),
            thinking: false,
            phase: Phase::Final,
        },
        started_at: None,
        at: None,
    };
    assert_eq!(
        group(std::slice::from_ref(&empty), &unasked(), plain).len(),
        0
    );
    assert_eq!(group::<Item>(&[], &unasked(), plain).len(), 0);
    // A message that has not streamed its first bytes yet is the same
    // shape, and must come back once it has them.
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        empty,
        text("a1", Role::Assistant, Phase::Final, false),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(turns.len(), 1);
    assert_eq!(
        slots(&turns[0]),
        [(2, Slot::Prose)],
        "only the item with a body occupies a slot"
    );
}

/// What the Claude adapter makes of a thinking block. Most arrive as
/// `{"type":"thinking","thinking":"","signature":"…"}`, and a redacted
/// one is given a placeholder; Codex can send an empty summary part.
fn thought(id: &str, body: &str, started_at: u64, at: u64) -> Item {
    Item {
        id: id.into(),
        role: Role::Assistant,
        content: ItemContent::Text {
            text: body.into(),
            thinking: true,
            phase: Phase::Commentary,
        },
        started_at: Some(started_at),
        at: Some(at),
    }
}

fn timed(mut item: Item, started_at: u64, at: u64) -> Item {
    item.started_at = Some(started_at);
    item.at = Some(at);
    item
}

#[test]
fn reasoning_with_nothing_to_read_neither_draws_nor_splits_its_commands() {
    for body in ["", "  \n", "[Redacted thinking]", "** **"] {
        let items = vec![
            text("prompt", Role::User, Phase::Final, false),
            thought("t1", body, 1_000, 2_000),
            timed(command("c1", ToolStatus::Succeeded), 2_000, 3_000),
            thought("t2", body, 3_000, 13_000),
            timed(command("c2", ToolStatus::Succeeded), 13_000, 14_000),
            thought("t3", body, 14_000, 14_200),
            timed(command("c3", ToolStatus::Succeeded), 14_200, 15_000),
            thought("t4", body, 15_000, 23_000),
            timed(
                text("answer", Role::Assistant, Phase::Final, false),
                23_000,
                24_000,
            ),
        ];
        let turns = group(&items, &unasked(), plain);
        assert_eq!(turns.len(), 1, "{body:?}");
        assert_eq!(steps(&turns[0]), [2, 4, 6], "one group of commands");
        assert_eq!(slots(&turns[0]), [(8, Slot::Prose)], "no thought rows");
        assert_eq!(turns[0].summary, "Ran 3 commands");
        // The first thought began the work and the last one ran until
        // the answer: both still count.
        assert_eq!(turns[0].working_for(u64::MAX), Some(23_000));
    }
}

#[test]
fn reasoning_with_a_summary_keeps_its_row_among_contentless_thoughts() {
    let items = vec![
        text("prompt", Role::User, Phase::Final, false),
        thought("empty", "", 1_000, 2_000),
        timed(command("c1", ToolStatus::Succeeded), 2_000, 3_000),
        thought(
            "summarized",
            "**Checking the build**\n\nIt fails.",
            3_000,
            5_000,
        ),
        timed(command("c2", ToolStatus::Succeeded), 5_000, 6_000),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(turns.len(), 1);
    assert_eq!(steps(&turns[0]), [2, 3, 4]);
    assert_eq!(turns[0].steps[1].slot, Slot::Thinking);
    assert!(slots(&turns[0]).is_empty());
}

#[test]
fn a_question_after_contentless_reasoning_still_ends_its_group() {
    let items = vec![
        text("prompt", Role::User, Phase::Final, false),
        timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
        thought("t", "", 2_000, 3_000),
        timed(command("c2", ToolStatus::Succeeded), 5_000, 6_000),
    ];
    let asked = HashSet::from(["t".to_owned()]);
    let turns = group(&items, &asked, plain);
    assert_eq!(turns.len(), 2, "the work after the answer is its own group");
    assert_eq!(steps(&turns[0]), [1]);
    assert_eq!(steps(&turns[1]), [3]);
    assert_eq!(turns[0].working_for(u64::MAX), Some(2_000));
}

#[test]
fn contentless_reasoning_after_an_answer_counts_toward_the_work_it_led_to() {
    let items = vec![
        text("prompt", Role::User, Phase::Final, false),
        timed(
            text("said", Role::Assistant, Phase::Final, false),
            1_000,
            2_000,
        ),
        thought("t", "", 2_000, 9_000),
        timed(command("c", ToolStatus::Succeeded), 9_000, 10_000),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(turns.len(), 2);
    assert_eq!(steps(&turns[1]), [3]);
    assert!(slots(&turns[1]).is_empty());
    assert_eq!(turns[1].working_for(u64::MAX), Some(8_000));
    // While the agent is still thinking, nothing new is drawn: the
    // working indicator says so.
    let thinking = group(&items[..3], &unasked(), plain);
    assert_eq!(thinking.len(), 1);
    assert_eq!(slots(&thinking[0]), [(1, Slot::Prose)]);
    assert!(group(&[thought("alone", "", 0, 1)], &unasked(), plain).is_empty());
}

/// Grouping for an agent still at work on the newest item.
struct Working;

impl<'c> Presented<'c> for Working {
    fn coordinated(&self, _item: &Item) -> Option<&'c Coordinated> {
        None
    }
    fn working(&self) -> bool {
        true
    }
}

#[test]
fn a_group_keeps_counting_while_the_agent_thinks_after_its_steps() {
    let items = vec![
        text("prompt", Role::User, Phase::Final, false),
        timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
        timed(command("c2", ToolStatus::Succeeded), 2_000, 3_000),
        thought("t", "", 3_000, 4_000),
    ];
    let turns = group(&items, &unasked(), Working);
    assert!(
        turns[0].running,
        "the hidden thought is work still going on"
    );
    assert_eq!(turns[0].working_for(20_000), Some(19_000));
    assert_eq!(turns[0].summary, "Ran 2 commands");
    // Once the agent stops, the group ends where its thinking did.
    let turns = group(&items, &unasked(), plain);
    assert!(!turns[0].running);
    assert_eq!(turns[0].working_for(20_000), Some(3_000));
    // A thought that is not the newest item has finished.
    let mut later = items.clone();
    later.push(timed(command("c3", ToolStatus::Succeeded), 4_000, 5_000));
    assert!(!group(&later, &unasked(), Working)[0].running);
}

#[test]
fn a_lone_step_followed_by_thinking_keeps_its_group_thinking() {
    let items = vec![
        text("prompt", Role::User, Phase::Final, false),
        timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
        thought("t", "", 2_000, 3_000),
    ];
    let turns = group(&items, &unasked(), Working);
    assert!(turns[0].thinking);
    assert!(
        turns[0].running && !turns[0].summary.contains(" · "),
        "{}",
        turns[0].summary
    );
    assert!(!group(&items, &unasked(), plain)[0].thinking);
}

#[test]
fn thinking_after_the_agent_spoke_does_not_restart_its_group() {
    let items = vec![
        text("prompt", Role::User, Phase::Final, false),
        timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
        timed(
            text("said", Role::Assistant, Phase::Final, false),
            2_000,
            3_000,
        ),
        thought("t", "", 3_000, 4_000),
    ];
    let turns = group(&items, &unasked(), Working);
    assert_eq!(turns.len(), 1);
    assert!(!turns[0].running, "the thought belongs to work not begun");
}

fn pauses(turn: &Turn) -> Vec<(usize, usize, u64)> {
    turn.pauses
        .iter()
        .map(|pause| (pause.after, pause.index, pause.millis))
        .collect()
}

#[test]
fn an_open_strip_lists_long_hidden_thinking_where_it_fell() {
    let items = vec![
        text("prompt", Role::User, Phase::Final, false),
        thought("t0", "", 500, 1_000),
        timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
        // A run of two thoughts is one stretch of thinking.
        thought("t1", "", 2_000, 9_000),
        thought("t2", "[Redacted thinking]", 9_000, 19_000),
        timed(command("c2", ToolStatus::Succeeded), 19_000, 20_000),
        // The ordinary pause between steps stays hidden.
        thought("t3", "", 20_000, 21_500),
        timed(command("c3", ToolStatus::Succeeded), 21_500, 22_000),
        thought("t4", "", 22_000, 25_000),
        timed(
            text("answer", Role::Assistant, Phase::Final, false),
            25_000,
            26_000,
        ),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(turns.len(), 1);
    assert_eq!(steps(&turns[0]), [2, 5, 7]);
    assert_eq!(pauses(&turns[0]), [(1, 3, 17_000), (3, 8, 3_000)]);
    assert_eq!(
        turns[0].summary, "Ran 3 commands",
        "the header is unchanged"
    );
    assert_eq!(turns[0].working_for(u64::MAX), Some(25_500));
}

#[test]
fn thinking_still_going_on_is_not_listed_until_it_ends() {
    let items = vec![
        text("prompt", Role::User, Phase::Final, false),
        timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
        timed(command("c2", ToolStatus::Succeeded), 2_000, 3_000),
        thought("t", "", 3_000, 9_000),
    ];
    assert!(pauses(&group(&items, &unasked(), Working)[0]).is_empty());
    assert_eq!(
        pauses(&group(&items, &unasked(), plain)[0]),
        [(2, 3, 6_000)]
    );
}

#[test]
fn thinking_after_an_answer_opens_the_strip_of_the_work_it_led_to() {
    let items = vec![
        text("prompt", Role::User, Phase::Final, false),
        timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
        timed(
            text("said", Role::Assistant, Phase::Final, false),
            2_000,
            3_000,
        ),
        thought("t", "", 3_000, 9_000),
        timed(command("c2", ToolStatus::Succeeded), 9_000, 10_000),
        timed(command("c3", ToolStatus::Succeeded), 10_000, 11_000),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(turns.len(), 2);
    assert!(pauses(&turns[0]).is_empty());
    assert_eq!(pauses(&turns[1]), [(0, 3, 6_000)]);
    assert_eq!(turns[1].working_for(u64::MAX), Some(8_000));
}

#[test]
fn a_question_ends_the_thinking_listed_before_it() {
    let items = vec![
        text("prompt", Role::User, Phase::Final, false),
        timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
        timed(command("c2", ToolStatus::Succeeded), 2_000, 3_000),
        thought("before", "", 3_000, 6_000),
        // Answered a minute later.
        thought("after", "", 60_000, 65_000),
        timed(command("c3", ToolStatus::Succeeded), 65_000, 66_000),
        timed(command("c4", ToolStatus::Succeeded), 66_000, 67_000),
    ];
    let asked = HashSet::from(["before".to_owned()]);
    let turns = group(&items, &asked, plain);
    assert_eq!(turns.len(), 2);
    assert_eq!(pauses(&turns[0]), [(2, 3, 3_000)]);
    assert_eq!(pauses(&turns[1]), [(0, 4, 5_000)]);
    // Thinking after an answer ends at a question too, whether it would
    // have led the next strip or followed the group's prose.
    for (said, phase) in [("answer", Phase::Final), ("progress", Phase::Commentary)] {
        let mut items = items.clone();
        items.insert(
            3,
            timed(text(said, Role::Assistant, phase, false), 3_000, 3_000),
        );
        let turns = group(&items, &asked, plain);
        let last = turns.last().expect("the work after the question");
        assert_eq!(steps(last), [6, 7], "{said}");
        assert_eq!(pauses(last), [(0, 5, 5_000)], "{said}");
    }
}

#[test]
fn a_question_ends_the_thinking_counted_toward_the_next_group() {
    let items = vec![
        text("prompt", Role::User, Phase::Final, false),
        timed(
            text("answer", Role::Assistant, Phase::Final, false),
            1_000,
            2_000,
        ),
        thought("before", "", 2_000, 5_000),
        // Answered a minute later.
        thought("after", "", 60_000, 63_000),
        timed(command("c", ToolStatus::Succeeded), 63_000, 64_000),
    ];
    let asked = HashSet::from(["before".to_owned()]);
    let turns = group(&items, &asked, plain);
    let last = turns.last().expect("the work after the question");
    assert_eq!(steps(last), [4]);
    // Neither the thought before the question nor the reader's minute
    // counts toward the work the answer led to.
    assert_eq!(last.working_for(u64::MAX), Some(4_000));
    assert_eq!(
        group(&items, &unasked(), plain)
            .last()
            .expect("the work after the answer")
            .working_for(u64::MAX),
        Some(62_000),
        "unasked, the same thinking leads to the work after it"
    );
}

#[test]
fn a_group_waiting_on_a_question_after_its_thinking_stops_counting() {
    let items = vec![
        text("prompt", Role::User, Phase::Final, false),
        timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
        timed(command("c2", ToolStatus::Succeeded), 2_000, 3_000),
        thought("before", "", 3_000, 6_000),
    ];
    let asked = HashSet::from(["before".to_owned()]);
    let turns = group(&items, &asked, Working);
    assert_eq!(turns.len(), 1);
    assert!(!turns[0].running);
    assert!(!turns[0].thinking);
    assert_eq!(pauses(&turns[0]), [(2, 3, 3_000)]);
}

#[test]
fn thinking_after_a_groups_narration_leaves_its_strip_finished() {
    let items = vec![
        text("prompt", Role::User, Phase::Final, false),
        timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
        timed(
            text("progress", Role::Assistant, Phase::Commentary, false),
            2_000,
            3_000,
        ),
        thought("t", "", 3_000, 9_000),
    ];
    let turns = group(&items, &unasked(), Working);
    assert_eq!(turns.len(), 1);
    assert!(!turns[0].running, "the thought fell below the strip");
    assert!(!turns[0].thinking);
    assert!(turns[0].pauses.is_empty());
}

#[test]
fn thinking_below_a_strip_is_not_listed_in_it() {
    let items = vec![
        text("prompt", Role::User, Phase::Final, false),
        timed(command("c1", ToolStatus::Succeeded), 1_000, 2_000),
        timed(command("c2", ToolStatus::Succeeded), 2_000, 3_000),
        timed(
            text("progress", Role::Assistant, Phase::Commentary, false),
            3_000,
            4_000,
        ),
        thought("t", "", 4_000, 9_000),
        timed(command("c3", ToolStatus::Succeeded), 9_000, 10_000),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(turns.len(), 2);
    assert!(turns.iter().all(|turn| turn.pauses.is_empty()));
}

#[test]
fn a_thought_gaining_its_first_readable_line_changes_structure() {
    use std::sync::Arc;
    let before = vec![Arc::new(thought("t", "", 0, 1))];
    let after = vec![Arc::new(thought("t", "**Planning**", 0, 1))];
    assert!(!same_structure(&before, &after));
    let more = vec![Arc::new(thought("t", "**Planning** the fix", 0, 1))];
    assert!(same_structure(&after, &more));
}

/// The view renders prompt, tools, prose for each group. Every streaming
/// prefix must reproduce arrival order, including system notices, images,
/// and empty text that gains its first bytes after later items arrive.
#[test]
fn interleaved_transcript_groups_render_in_arrival_order() {
    let mut items = vec![
        text("prompt", Role::User, Phase::Final, false),
        text("reasoning", Role::Assistant, Phase::Final, true),
        command("tool1", ToolStatus::Succeeded),
        command("tool2", ToolStatus::Running),
        text("progress", Role::Assistant, Phase::Commentary, false),
        command("tool3", ToolStatus::Succeeded),
        text("notice", Role::System, Phase::Final, false),
        Item {
            id: "image".into(),
            role: Role::Assistant,
            content: ItemContent::Image {
                path: "/fixture.png".into(),
                description: "Preview".into(),
                reference: None,
                steered: false,
            },
            started_at: None,
            at: None,
        },
        command("tool4", ToolStatus::Succeeded),
        text("answer", Role::Assistant, Phase::Final, false),
    ];
    let rendered = |items: &[Item]| {
        group(items, &unasked(), plain)
            .into_iter()
            .flat_map(|turn| {
                turn.prompt
                    .into_iter()
                    .chain(turn.steps.into_iter().map(|placed| placed.index))
                    .chain(turn.prose.into_iter().map(|placed| placed.index))
            })
            .collect::<Vec<_>>()
    };
    for end in 0..=items.len() {
        assert_eq!(rendered(&items[..end]), (0..end).collect::<Vec<_>>());
    }
    let ItemContent::Text { text, .. } = &mut items[4].content else {
        unreachable!()
    };
    text.clear();
    assert_eq!(
        rendered(&items),
        (0..items.len())
            .filter(|index| *index != 4)
            .collect::<Vec<_>>()
    );
    let ItemContent::Text { text, .. } = &mut items[4].content else {
        unreachable!()
    };
    *text = "Progress before tool3".into();
    assert_eq!(rendered(&items), (0..items.len()).collect::<Vec<_>>());
    let turns = group(&items, &unasked(), plain);
    // The thought before the first tool is listed with it, in the
    // prompt's group.
    let tools = turns.iter().find(|turn| steps(turn) == [1, 2, 3]).unwrap();
    assert_eq!(tools.key, "prompt");
    assert!(tools.running);
}

#[test]
fn exact_targets_that_start_with_verbs_keep_their_bytes() {
    for (action, target, expected) in [
        (
            CommandAction::Read,
            "Read λ notes.md",
            "Read Read λ notes.md",
        ),
        (CommandAction::Search, "Search TODO", "Searched Search TODO"),
        (CommandAction::List, "List *.rs", "Listed List *.rs"),
    ] {
        let content = ItemContent::Command {
            label: target.into(),
            command: target.into(),
            working_directory: "/workspace".into(),
            action,
            status: ToolStatus::Succeeded,
            exit_code: None,
            duration_ms: None,
            output: String::new(),
        };
        assert_eq!(step_label(&content), target);
        let item = Item {
            id: "exact".into(),
            role: Role::Assistant,
            content,
            started_at: None,
            at: None,
        };
        assert_eq!(group(&[item], &unasked(), plain)[0].summary, expected);
    }
}

/// A read, a search and a listing say what they did once, whether the
/// label is the target an adapter writes now or the verb and target a
/// transcript stored earlier.
#[test]
fn a_classified_command_states_its_verb_once() {
    let command = |action, label: &str| ItemContent::Command {
        label: label.into(),
        command: "sed -n 1,20p src/app.rs".into(),
        working_directory: String::new(),
        action,
        status: ToolStatus::Succeeded,
        exit_code: None,
        duration_ms: None,
        output: String::new(),
    };
    for (action, label, row) in [
        (CommandAction::Read, "src/app.rs", "Read src/app.rs"),
        (CommandAction::Read, "Read src/app.rs", "Read src/app.rs"),
        (CommandAction::Search, "TODO in src", "Searched TODO in src"),
        (CommandAction::Search, "Search TODO", "Searched TODO"),
        (CommandAction::List, "**/*.rs", "Listed **/*.rs"),
        (CommandAction::List, "List src", "Listed src"),
        // A shell command's label is the provider's own description,
        // which would repeat the verb; the row names the command.
        (
            CommandAction::Run,
            "Read the logs",
            "Ran sed -n 1,20p src/app.rs",
        ),
        // Only the stored verb is taken off, and never the whole label.
        (CommandAction::Read, "Search.md", "Read Search.md"),
        (CommandAction::Read, "Read ", "Read Read "),
    ] {
        let content = command(action, label);
        assert_eq!(
            format!("{} {}", step_verb(&content), step_label(&content)),
            row,
            "{action:?} {label:?}"
        );
        // A group of one step is summarized as that step's row.
        let items = [Item {
            id: "step".into(),
            role: Role::Assistant,
            content,
            started_at: None,
            at: None,
        }];
        // The strip's one line drops a label's trailing space; a shell
        // command that only printed part of a file read it.
        let summary = if action == CommandAction::Run {
            "Read src/app.rs"
        } else {
            row.trim_end()
        };
        assert_eq!(group(&items, &unasked(), plain)[0].summary, summary);
    }
}

/// A shell row names what ran; the provider's description of it is kept
/// for the detail rather than read as a second verb.
#[test]
fn a_described_shell_command_is_named_by_its_command() {
    let run = |label: &str, command: &str| ItemContent::Command {
        label: label.into(),
        command: command.into(),
        working_directory: String::new(),
        action: CommandAction::Run,
        status: ToolStatus::Failed,
        exit_code: Some(101),
        duration_ms: None,
        output: String::new(),
    };
    let described = run("Run tests for module 295", "cargo test --lib module_295");
    assert_eq!(
        format!("{} {}", step_verb(&described), step_label(&described)),
        "Ran cargo test --lib module_295"
    );
    assert_eq!(
        command_description(&described),
        Some("Run tests for module 295")
    );
    // Its first line says what a one-line command does; a script's does not.
    assert_eq!(script_description(&described), None);
    let script = run(
        "Count failures by module",
        "python3 - <<'EOF'\nprint(1)\nEOF",
    );
    assert_eq!(step_label(&script), "python3 - <<'EOF'");
    assert_eq!(
        script_description(&script),
        Some("Count failures by module")
    );
    assert_eq!(script_description(&run("", "python3 - <<'EOF'\nEOF")), None);
    // A label that is or merely restates the command, or no label, adds nothing.
    assert_eq!(command_description(&run("cargo test", "cargo test")), None);
    assert_eq!(
        command_description(&run("Run cargo test", "cargo test")),
        None
    );
    assert_eq!(
        command_description(&run("Ran `cargo test`.", "cargo test")),
        None
    );
    assert_eq!(
        command_description(&run("Execute cargo test", "cargo test")),
        None
    );
    assert_eq!(command_description(&run("", "cargo test")), None);
    // Without a command the description is the row.
    let bare = run("Run tests", "");
    assert_eq!(step_label(&bare), "Run tests");
    assert_eq!(command_description(&bare), None);
    let items = [Item {
        id: "step".into(),
        role: Role::Assistant,
        content: described,
        started_at: None,
        at: None,
    }];
    assert_eq!(
        group(&items, &unasked(), plain)[0].summary,
        "Ran cargo test --lib module_295"
    );
}

/// A group whose one command is not yet known, as while the model
/// writes it, names it as a command, or by the description it has,
/// rather than reading "Running" with nothing after it.
#[test]
fn a_group_of_a_command_not_yet_known_names_it_as_one() {
    for (label, summary) in [
        ("", "Running a command"),
        ("npm run dev", "Running npm run dev"),
    ] {
        let items = [Item {
            id: "step".into(),
            role: Role::Assistant,
            content: ItemContent::Command {
                label: label.into(),
                command: String::new(),
                working_directory: String::new(),
                action: CommandAction::Run,
                status: ToolStatus::Running,
                exit_code: None,
                duration_ms: None,
                output: String::new(),
            },
            started_at: None,
            at: None,
        }];
        assert_eq!(group(&items, &unasked(), plain)[0].summary, summary);
    }
}

/// The plan Claude proposes shows its draft's text, so the draft's own edit is
/// a step like any other, while an edit to the project keeps its card.
#[test]
fn a_draft_of_a_plan_is_a_step_and_not_a_card() {
    let edit = |paths: &[&str], status| Item {
        id: "e1".into(),
        role: Role::Assistant,
        content: ItemContent::Changes {
            changes: paths
                .iter()
                .map(|path| FileChange {
                    lines: crate::chat::LineOrigin::File,
                    path: (*path).into(),
                    kind: ChangeKind::Added,
                    diff: "+# Plan\n".into(),
                    patch_too_large: false,
                })
                .collect(),
            status,
        },
        started_at: None,
        at: None,
    };
    const DRAFT: &str = "/home/someone/.claude/plans/quiet-river.md";
    const PROJECT: &str = "/project/plans/quiet-river.md";
    assert!(!is_carded_edit(&edit(&[DRAFT], ToolStatus::Succeeded)));
    assert!(is_carded_edit(&edit(&[PROJECT], ToolStatus::Succeeded)));
    // Nothing in the project goes without its card.
    assert!(is_carded_edit(&edit(
        &[DRAFT, PROJECT],
        ToolStatus::Succeeded
    )));
    assert!(!is_carded_edit(&edit(&[PROJECT], ToolStatus::Failed)));
    assert!(!is_carded_edit(&edit(&[], ToolStatus::Succeeded)));
}

/// A group still preparing an edit says so, rather than summarizing only
/// the steps that have finished describing themselves.
#[test]
fn a_group_counts_an_edit_still_being_prepared() {
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        command("c1", ToolStatus::Failed),
        Item {
            id: "e1".into(),
            role: Role::Assistant,
            content: ItemContent::Changes {
                changes: Vec::new(),
                status: ToolStatus::Running,
            },
            started_at: None,
            at: None,
        },
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(turns[0].summary, "Preparing an edit, ran a command");
}

/// A skill is told as read and context as added, not as tools used.
#[test]
fn a_group_reads_skills_and_adds_context_rather_than_using_tools() {
    let tool = |id: &str, name: &str| Item {
        id: id.into(),
        role: Role::Assistant,
        content: ItemContent::Tool {
            name: name.into(),
            input: String::new(),
            output: String::new(),
            status: ToolStatus::Succeeded,
        },
        started_at: None,
        at: None,
    };
    let summary = |steps: Vec<Item>| {
        let mut items = vec![text("u1", Role::User, Phase::Final, false)];
        items.extend(steps);
        group(&items, &unasked(), plain)[0].summary.clone()
    };
    assert_eq!(
        summary(vec![
            command("c1", ToolStatus::Succeeded),
            tool("s1", "Skill"),
            tool("x1", "Claude context"),
        ]),
        "Ran a command, read a skill, added context"
    );
    assert_eq!(
        summary(vec![
            tool("s1", "Skill"),
            tool("s2", "Skill"),
            tool("t1", "mcp__docs__search"),
            tool("h1", "Hook context"),
            tool("h2", "Hook context"),
        ]),
        "Read 2 skills, used a tool, added context 2 times"
    );
}

/// A group of one step names it on one line, bounded, however long the
/// script it ran: the strip cuts it to the pane and the open row shows
/// the whole of it.
#[test]
fn a_one_step_summary_is_one_bounded_line() {
    let mut item = command("c1", ToolStatus::Succeeded);
    if let ItemContent::Command { command, .. } = &mut item.content {
        *command = format!("cd /tmp; {}\necho second line", "echo x; ".repeat(100));
    }
    let items = vec![text("u1", Role::User, Phase::Final, false), item];
    let summary = &group(&items, &unasked(), plain)[0].summary;
    // The leading `cd` is where it ran, which the row says otherwise.
    assert!(summary.starts_with("Ran echo x; echo x;"), "{summary}");
    assert!(!summary.contains('\n'), "{summary}");
    assert_eq!(summary.chars().count(), SUMMARY_LIMIT, "{summary}");
    assert!(!summary.ends_with('…'));
    // Disclosing the row shows later lines without an injected ellipsis.
    assert_eq!(headline("Ran cat <<EOF\nbody\nEOF".into()), "Ran cat <<EOF");
    assert_eq!(headline("Ran ls".into()), "Ran ls");
}

/// Tool rows say what each call did, and the group counts them by what
/// they did, so neither repeats "Called" on every line. A group of several
/// files counts them rather than reading "Edited File changes".
#[test]
fn tool_rows_say_what_they_did_and_groups_count_them_once() {
    let tool = |id: &str, name: &str, input: &str| Item {
        id: id.into(),
        role: Role::Assistant,
        content: ItemContent::Tool {
            name: name.into(),
            input: input.into(),
            output: String::new(),
            status: ToolStatus::Succeeded,
        },
        started_at: None,
        at: None,
    };
    let skill = tool("t1", "Skill", r#"{"skill":"writing-copy"}"#);
    let title = Title::of(
        "Skill",
        r#"{"skill":"writing-copy"}"#,
        ToolStatus::Succeeded,
    );
    let (verb, label) = step_title(&skill.content, Some(&title));
    assert_eq!((verb, label.as_ref()), ("Read skill", "writing-copy"));
    // Without its title the row names the tool alone: nothing reads the
    // call's input while drawing it.
    assert_eq!(step_title(&skill.content, None), ("", "Skill".into()));
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        skill,
        tool("t2", "mcp__linear__get_issue", r#"{"id":"ENG-1"}"#),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(turns[0].summary, "Read a skill, used a tool");
    let only = vec![
        text("u1", Role::User, Phase::Final, false),
        tool("t1", "mcp__linear__get_issue", "{}"),
    ];
    assert_eq!(
        group(&only, &unasked(), plain)[0].summary,
        "Used Linear: get issue"
    );
    let change = |path: &str| chat::FileChange {
        lines: crate::chat::LineOrigin::File,
        path: path.into(),
        kind: chat::ChangeKind::Updated,
        diff: String::new(),
        patch_too_large: false,
    };
    let edits = ItemContent::Changes {
        changes: vec![change("a.rs"), change("b.rs")],
        status: ToolStatus::Succeeded,
    };
    assert_eq!(
        format!("{} {}", step_verb(&edits), step_label(&edits)),
        "Edited 2 files"
    );
}

#[test]
fn a_command_names_its_directory_only_when_it_ran_elsewhere() {
    let root = std::path::Path::new("/home/user/project");
    assert_eq!(command_caption("", root), "Command");
    assert_eq!(command_caption("/home/user/project", root), "Command");
    assert_eq!(command_caption("/home/user/project/", root), "Command");
    assert_eq!(
        command_caption("/home/user/project/crates/../", root),
        "Command"
    );
    assert_eq!(
        command_caption("/home/user/project/crates/ui", root),
        "crates/ui"
    );
    assert_eq!(
        command_caption("/home/user/project-two", root),
        "/home/user/project-two"
    );
    assert_eq!(command_caption("/tmp", root), "/tmp");
}

/// What grouping reads of a conversation that launched agents: each
/// step's reading, the agent each report came from, and the agents the
/// provider addresses by something other than the ID they are listed by.
struct Launches<'c> {
    readings: &'c HashMap<&'static str, Coordinated>,
    reporters: HashMap<&'static str, &'static str>,
    addresses: HashMap<&'static str, &'static str>,
}

impl<'c> Presented<'c> for Launches<'c> {
    fn coordinated(&self, item: &Item) -> Option<&'c Coordinated> {
        self.readings.get(item.id.as_str())
    }
    fn listed(&self, address: &str) -> Option<&'c str> {
        self.addresses.get(address).copied()
    }
    fn reported_by(&self, item: &Item) -> Option<&'c str> {
        self.reporters.get(item.id.as_str()).copied()
    }
}

/// A launch of one agent in the background, listed as `agent`.
fn launch(agent: &str) -> Coordinated {
    use crate::chat::coordination::{Coordination, Delegate, Kind, Outcome, Spawn, Text};
    Coordinated::new(Coordination {
        kind: Kind::Spawn(Spawn {
            agents: vec![Delegate {
                name: String::new(),
                kind: String::new(),
                description: "Review".into(),
                prompt: Text::Inline("Review the change.".into()),
            }],
            ..Spawn::default()
        }),
        outcome: Outcome::default(),
        subagents: vec![agent.to_owned()],
        cli: false,
        sequence: None,
    })
}

/// An agent's report on the work it was given.
fn report(id: &str) -> Item {
    Item {
        id: id.into(),
        role: Role::User,
        content: ItemContent::Delivery {
            kind: chat::DeliveryKind::Report,
            from: String::new(),
            sender: format!("task-{id}"),
            summary: "Agent \"Review\" finished".into(),
            body: "Looks right.".into(),
        },
        started_at: None,
        at: None,
    }
}

/// Each helper is one row, where it was started: the report it comes
/// back with folds into its launch rather than listing it again, and
/// what the agent says once it has read the report is work of its own.
/// A report that answers a later message to its agent, comes from an
/// agent no launch here started, or was what the reader was asked
/// something after keeps its row.
#[test]
fn an_agents_report_folds_into_the_row_that_launched_it() {
    let readings = HashMap::from([
        ("l1", launch("toolu_a")),
        ("l2", launch("toolu_b")),
        ("m1", {
            let mut reading = sent("agent-b", "Check the tests too.")
                .step()
                .reading
                .clone();
            reading.subagents = vec!["agent-b".into()];
            Coordinated::new(reading)
        }),
    ]);
    let presented = || Launches {
        readings: &readings,
        reporters: HashMap::from([("r1", "toolu_a"), ("r2", "toolu_b"), ("r3", "toolu_c")]),
        addresses: HashMap::from([("agent-b", "toolu_b")]),
    };
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        command("l1", ToolStatus::Succeeded),
        command("l2", ToolStatus::Succeeded),
        text("a1", Role::Assistant, Phase::Final, false),
        report("r1"),
        text("a2", Role::Assistant, Phase::Final, false),
        command("m1", ToolStatus::Succeeded),
        report("r2"),
        report("r3"),
    ];
    let at = |id: &str| items.iter().position(|item| item.id == id).unwrap();
    let drawn = |turns: &[Turn], index: usize| {
        turns.iter().any(|turn| {
            turn.prompt.contains(&index)
                || turn
                    .work()
                    .chain(&turn.prose)
                    .any(|placed| placed.index == index)
        })
    };
    let turns = group(&items, &unasked(), presented());
    assert!(!drawn(&turns, at("r1")), "{turns:#?}");
    let launched = turns
        .iter()
        .find(|turn| turn.prose.iter().any(|placed| placed.index == at("l1")))
        .unwrap();
    assert_eq!(launched.reports, [(at("l1"), at("r1"))]);
    // It draws no row, but what the lead had said by then ended a turn.
    assert!(launched.handed_back, "{turns:#?}");
    // What the lead said after reading it is not more of its answer
    // before.
    assert!(
        !launched.prose.iter().any(|placed| placed.index == at("a2")),
        "{turns:#?}"
    );
    assert!(drawn(&turns, at("a2")));
    // Sent more work, the agent's next report answers that message.
    for kept in ["r2", "r3"] {
        assert!(
            turns.iter().any(|turn| turn.prompt.contains(&at(kept))),
            "{kept}: {turns:#?}"
        );
    }
    assert_eq!(
        turns.iter().map(|turn| turn.reports.len()).sum::<usize>(),
        1
    );
    let asked = HashSet::from(["r1".to_owned()]);
    let turns = group(&items, &asked, presented());
    assert!(
        turns.iter().any(|turn| turn.prompt.contains(&at("r1"))),
        "{turns:#?}"
    );
}

/// A notice that an agent ended, saying `body` about it.
fn notice(id: &str, body: &str) -> Item {
    Item {
        content: ItemContent::Delivery {
            kind: chat::DeliveryKind::Notice,
            from: String::new(),
            sender: format!("task-{id}"),
            summary: "Agent \"Review\" finished".into(),
            body: body.into(),
        },
        ..report(id)
    }
}

/// That an agent ended, with nothing more to say, is what its row shows,
/// whether the notice comes before its report or after one it handed
/// back itself; a notice that says something more, such as that the
/// agent ended without reporting, keeps its row.
#[test]
fn a_notice_that_only_says_an_agent_ended_goes_with_its_row() {
    let readings = HashMap::from([("l1", launch("toolu_a")), ("l2", launch("toolu_b"))]);
    let presented = Launches {
        readings: &readings,
        reporters: HashMap::from([
            ("n1", "toolu_a"),
            ("r1", "toolu_a"),
            ("n2", "toolu_a"),
            ("n3", "toolu_b"),
            ("n4", "toolu_c"),
        ]),
        addresses: HashMap::new(),
    };
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        command("l1", ToolStatus::Succeeded),
        command("l2", ToolStatus::Succeeded),
        text("a1", Role::Assistant, Phase::Final, false),
        notice("n1", ""),
        report("r1"),
        notice("n2", ""),
        notice("n3", "The subagent ended without delivering a report"),
        notice("n4", ""),
    ];
    let at = |id: &str| items.iter().position(|item| item.id == id).unwrap();
    let drawn = |turns: &[Turn], index: usize| {
        turns.iter().any(|turn| {
            turn.prompt.contains(&index)
                || turn
                    .work()
                    .chain(&turn.prose)
                    .any(|placed| placed.index == index)
        })
    };
    let turns = group(&items, &unasked(), presented);
    for gone in ["n1", "r1", "n2"] {
        assert!(!drawn(&turns, at(gone)), "{gone}: {turns:#?}");
    }
    for kept in ["n3", "n4"] {
        assert!(drawn(&turns, at(kept)), "{kept}: {turns:#?}");
    }
    assert_eq!(
        turns
            .iter()
            .flat_map(|turn| turn.reports.iter().copied())
            .collect::<Vec<_>>(),
        [(at("l1"), at("r1"))]
    );
}

/// A message sent with a provider's own tool, as the step's reading
/// gives it: to `to`, saying `body`, queued for that agent.
fn sent(to: &str, body: &str) -> Coordinated {
    use crate::chat::coordination::{
        Coordination, Delivery, Kind, Outbound, OutboundKind, Outcome, Text,
    };
    Coordinated::new(Coordination {
        kind: Kind::Message(Outbound {
            kind: OutboundKind::Send,
            to: to.into(),
            body: Text::Inline(body.into()),
            summary: String::new(),
            waits: false,
        }),
        outcome: Outcome {
            delivery: Some(Delivery::Queued),
            ..Outcome::default()
        },
        subagents: Vec::new(),
        cli: false,
        sequence: None,
    })
}

/// Messages one after another fold into a group of their own, which
/// names the first, as the steps between two stretches of prose do. A
/// step between two runs keeps them apart, in the order they were sent.
#[test]
fn consecutive_messages_fold_into_their_own_group() {
    const FYI: &str = "FYI: main's ui lane is broken.";
    let readings: std::collections::HashMap<&str, Coordinated> = [
        ("m1", sent("fix-switcher", FYI)),
        ("m2", sent("main", FYI)),
        ("m3", sent("perf-ui", FYI)),
        ("m4", sent("fix-switcher", "Rebase over #3646.")),
        ("m5", sent("main", "Merged.")),
    ]
    .into_iter()
    .collect();
    let coordinated = |item: &Item| readings.get(item.id.as_str());
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        command("c1", ToolStatus::Succeeded),
        command("m1", ToolStatus::Succeeded),
        command("m2", ToolStatus::Succeeded),
        command("m3", ToolStatus::Failed),
        command("c2", ToolStatus::Succeeded),
        command("m4", ToolStatus::Succeeded),
        command("m5", ToolStatus::Succeeded),
        text("a1", Role::Assistant, Phase::Final, false),
    ];
    let turns = group(&items, &unasked(), coordinated);
    let shape: Vec<_> = turns
        .iter()
        .map(|turn| (turn.key.as_str(), turn.messages, steps(turn), slots(turn)))
        .collect();
    assert_eq!(
        shape,
        [
            ("u1", false, vec![1], vec![]),
            ("m1", true, vec![2, 3, 4], vec![]),
            ("c2", false, vec![5], vec![]),
            ("m4", true, vec![6, 7], vec![(8, Slot::Prose)]),
        ]
    );
    // The same words to each agent are one message said to all of
    // them; what did not go leads how they stand.
    assert_eq!(
        turns[1].summary,
        format!("Messaged 2 of 3 agents: {FYI} · 1 not sent · 2 queued")
    );
    assert_eq!(
        turns[1].glyph(),
        Some(Status::PartlyFailed),
        "one message not sent among three is a partial failure; the folded \
             message row draws its own state from the run, not this mark"
    );
    // Different words are told apart by whom they went to.
    assert_eq!(
        turns[3].summary,
        "Sent 2 messages to fix-switcher, main · Queued"
    );
}

/// One message alone stays the card it is, and so do messages that
/// something drawn between keeps apart.
#[test]
fn a_message_alone_stays_a_card() {
    let (first, second) = (sent("main", "one"), sent("perf-ui", "two"));
    let coordinated = |item: &Item| match item.id.as_str() {
        "m1" => Some(&first),
        "m2" => Some(&second),
        _ => None,
    };
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        command("m1", ToolStatus::Succeeded),
        text("n1", Role::Assistant, Phase::Commentary, false),
        command("m2", ToolStatus::Succeeded),
        text("a1", Role::Assistant, Phase::Final, false),
    ];
    let turns = group(&items, &unasked(), coordinated);
    assert_eq!(turns.len(), 1);
    assert!(!turns[0].messages);
    assert_eq!(
        slots(&turns[0]),
        [
            (1, Slot::Card),
            (2, Slot::Commentary),
            (3, Slot::Card),
            (4, Slot::Prose)
        ]
    );
}

/// Messages one command sent together are a run of messages by
/// themselves, as the same messages sent one call at a time are, and a
/// message sent after them joins it.
#[test]
fn messages_one_command_sent_are_a_run_of_their_own() {
    let both = Coordinated::of(vec![
        sent("main", "Rebase.").step().reading.clone(),
        sent("perf-ui", "Rebase too.").step().reading.clone(),
    ]);
    let after = sent("docs", "Done.");
    let coordinated = |item: &Item| match item.id.as_str() {
        "m1" => Some(&both),
        "m2" => Some(&after),
        _ => None,
    };
    let alone = vec![
        text("u1", Role::User, Phase::Final, false),
        text("n1", Role::Assistant, Phase::Commentary, false),
        command("m1", ToolStatus::Succeeded),
        text("a1", Role::Assistant, Phase::Final, false),
    ];
    let turns = group(&alone, &unasked(), coordinated);
    let shape: Vec<_> = turns
        .iter()
        .map(|turn| (turn.key.as_str(), turn.messages, steps(turn), slots(turn)))
        .collect();
    assert_eq!(
        shape,
        [
            ("u1", false, vec![], vec![(1, Slot::Commentary)]),
            ("m1", true, vec![2], vec![(3, Slot::Prose)]),
        ]
    );
    assert_eq!(
        turns[1].summary,
        "Sent 2 messages to main, perf-ui · Queued"
    );
    let joined = vec![
        text("u1", Role::User, Phase::Final, false),
        command("m1", ToolStatus::Succeeded),
        command("m2", ToolStatus::Succeeded),
    ];
    let turns = group(&joined, &unasked(), coordinated);
    assert_eq!(
        turns.len(),
        2,
        "{:?}",
        turns.iter().map(|turn| &turn.summary).collect::<Vec<_>>()
    );
    assert!(turns[1].messages);
    assert_eq!(steps(&turns[1]), [1, 2]);
    assert_eq!(
        turns[1].summary,
        "Sent 3 messages to main, perf-ui, docs · Queued"
    );
}

/// A message that opened its group becomes the group of messages it
/// starts, keyed by it as it was, and a message still sending keeps that
/// group working without taking the activity indicator, which its row
/// states in words.
#[test]
fn a_run_of_messages_opened_by_its_first_keeps_its_key() {
    let (first, second) = (sent("main", "same"), sent("perf-ui", "same"));
    let coordinated = |item: &Item| match item.id.as_str() {
        "m1" => Some(&first),
        "m2" => Some(&second),
        _ => None,
    };
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        text("a1", Role::Assistant, Phase::Final, false),
        command("m1", ToolStatus::Succeeded),
        command("m2", ToolStatus::Running),
    ];
    let turns = group(&items, &unasked(), coordinated);
    assert_eq!(turns.len(), 2);
    assert_eq!(slots(&turns[0]), [(1, Slot::Prose)]);
    assert_eq!(
        (turns[1].key.as_str(), turns[1].messages, steps(&turns[1])),
        ("m1", true, vec![2, 3])
    );
    assert!(turns[1].running);
    assert!(!turns[1].newest_running);
    assert_eq!(
        turns[1].summary,
        "Messaged 2 agents: same · 1 sending · 1 queued"
    );
}

/// Messages are one said to several only when the whole of each is the
/// same: a long one that differs past what a row shows is not.
#[test]
fn messages_that_differ_past_a_rows_reach_are_not_one() {
    let opening = "Main's ui lane is broken. ".repeat(20);
    let (first, second) = (
        sent("docs-review", &format!("{opening}Rebase first.")),
        sent("perf-audit", &format!("{opening}Wait for review.")),
    );
    let coordinated = |item: &Item| match item.id.as_str() {
        "m1" => Some(&first),
        "m2" => Some(&second),
        _ => None,
    };
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        command("m1", ToolStatus::Succeeded),
        command("m2", ToolStatus::Succeeded),
    ];
    let turns = group(&items, &unasked(), coordinated);
    assert_eq!(
        turns[1].summary,
        "Sent 2 messages to docs-review, perf-audit · Queued"
    );
}

/// The same words sent to one agent again, as a retry is, still say
/// whom they went to.
#[test]
fn a_message_sent_again_names_its_agent() {
    let (first, second) = (sent("main", "Rebase first."), sent("main", "Rebase first."));
    let coordinated = |item: &Item| match item.id.as_str() {
        "m1" => Some(&first),
        "m2" => Some(&second),
        _ => None,
    };
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        command("m1", ToolStatus::Succeeded),
        command("m2", ToolStatus::Succeeded),
    ];
    let turns = group(&items, &unasked(), coordinated);
    assert_eq!(
        turns[1].summary,
        "Sent 2 messages to main: Rebase first. · Queued"
    );
}

/// A send that failed is known by the name it was given and its retry
/// by the agent it reached; one agent sent the words twice is not two.
#[test]
fn a_failed_message_and_its_retry_are_to_one_agent() {
    let pinned = |message: Coordinated, agent: &str| {
        let mut reading = message.step().reading.clone();
        reading.subagents = vec![agent.to_owned()];
        Coordinated::new(reading)
    };
    let (first, second) = (
        pinned(sent("main", "Rebase first."), "main"),
        pinned(sent("main", "Rebase first."), "a0aac0bb3f21"),
    );
    let coordinated = |item: &Item| match item.id.as_str() {
        "m1" => Some(&first),
        "m2" => Some(&second),
        _ => None,
    };
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        command("m1", ToolStatus::Failed),
        command("m2", ToolStatus::Succeeded),
    ];
    let turns = group(&items, &unasked(), coordinated);
    assert_eq!(
        turns[1].summary,
        "Sent 1 of 2 messages to main: Rebase first. · 1 not sent · 1 queued"
    );
}

/// Agents this conversation does not list, each addressed by its own
/// ID, are as many agents as messages, whatever the rows call them.
#[test]
fn agents_known_only_by_id_are_each_their_own() {
    let readings: std::collections::HashMap<&str, Coordinated> = [
        ("m1", sent("019a3c2e", "Rebase first.")),
        ("m2", sent("019a7f10", "Rebase first.")),
        ("m3", sent("019b0d44", "Wait for review.")),
        ("m4", sent("019b5e91", "Merged.")),
    ]
    .into_iter()
    .map(|(id, message)| {
        let mut reading = message.step().reading.clone();
        if let crate::chat::coordination::Kind::Message(outbound) = &reading.kind {
            reading.subagents = vec![outbound.to.clone()];
        }
        (id, Coordinated::new(reading))
    })
    .collect();
    let coordinated = |item: &Item| readings.get(item.id.as_str());
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        command("m1", ToolStatus::Succeeded),
        command("m2", ToolStatus::Succeeded),
        command("c1", ToolStatus::Succeeded),
        command("m3", ToolStatus::Succeeded),
        command("m4", ToolStatus::Succeeded),
    ];
    let turns = group(&items, &unasked(), coordinated);
    assert!(
        turns[1]
            .summary
            .starts_with("Messaged 2 agents: Rebase first."),
        "{}",
        turns[1].summary
    );
    assert!(
        turns[3].summary.starts_with("Sent 2 messages to 2 agents"),
        "{}",
        turns[3].summary
    );
}

/// A `cagents` send that failed names only what it was given; its
/// retry also the session it reached, which is the same agent.
#[test]
fn a_failed_cli_message_and_its_retry_are_to_one_agent() {
    use crate::chat::coordination::{Arrival, Receipt};
    let cli = |receipt: Option<Receipt>| {
        let mut reading = sent("95fcd1b9", "Rebase first.").step().reading.clone();
        reading.cli = true;
        reading.outcome.delivery = None;
        reading.outcome.receipt = receipt;
        Coordinated::new(reading)
    };
    let (first, second) = (
        cli(None),
        cli(Some(Receipt {
            message: "4c1e".into(),
            recipient: "session 95fcd1b9 \"Fix the sidebar\"".into(),
            arrival: Arrival::WhenIdle,
        })),
    );
    let coordinated = |item: &Item| match item.id.as_str() {
        "m1" => Some(&first),
        "m2" => Some(&second),
        _ => None,
    };
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        command("m1", ToolStatus::Failed),
        command("m2", ToolStatus::Succeeded),
    ];
    let turns = group(&items, &unasked(), coordinated);
    assert!(
        turns[1]
            .summary
            .starts_with("Sent 1 of 2 messages to Fix the sidebar: Rebase first. · 1 not sent"),
        "{}",
        turns[1].summary
    );
}

/// Sessions that share a title, as new channels do, are told apart by
/// their IDs.
#[test]
fn sessions_sharing_a_title_are_each_their_own() {
    use crate::chat::coordination::{Arrival, Receipt};
    let cli = |session: &str| {
        let mut reading = sent(session, "Rebase.").step().reading.clone();
        reading.cli = true;
        reading.outcome.delivery = None;
        reading.outcome.receipt = Some(Receipt {
            message: "4c1e".into(),
            recipient: format!("session {session} \"New channel\""),
            arrival: Arrival::WhenIdle,
        });
        Coordinated::new(reading)
    };
    let (first, second) = (cli("aaaa1111"), cli("bbbb2222"));
    let coordinated = |item: &Item| match item.id.as_str() {
        "m1" => Some(&first),
        "m2" => Some(&second),
        _ => None,
    };
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        command("m1", ToolStatus::Succeeded),
        command("m2", ToolStatus::Succeeded),
    ];
    let turns = group(&items, &unasked(), coordinated);
    assert!(
        turns[1].summary.starts_with("Messaged 2 agents: Rebase."),
        "{}",
        turns[1].summary
    );
}

/// The first message of a run leaves the group it was drawn in, and
/// takes its time with it: the steps before it are measured as they
/// were.
#[test]
fn a_message_that_leaves_for_its_run_takes_its_time() {
    let (first, second) = (sent("docs-review", "same"), sent("perf-audit", "same"));
    let coordinated = |item: &Item| match item.id.as_str() {
        "m1" => Some(&first),
        "m2" => Some(&second),
        _ => None,
    };
    let mut tool = command("c1", ToolStatus::Succeeded);
    tool.started_at = Some(1_000);
    tool.at = Some(2_000);
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        tool,
        stamped(command("m1", ToolStatus::Succeeded), 30_000),
        stamped(command("m2", ToolStatus::Succeeded), 31_000),
    ];
    let turns = group(&items, &unasked(), coordinated);
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].working_for(90_000), Some(1_000));
    assert_eq!(turns[1].working_for(90_000), Some(1_000));
    // Hidden thinking between the messages goes with them too.
    let mut items = items;
    items.insert(3, thought("t", "", 30_000, 40_000));
    items[4].at = Some(41_000);
    let turns = group(&items, &unasked(), coordinated);
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].working_for(90_000), Some(1_000));
    assert_eq!(turns[1].working_for(90_000), Some(11_000));
}

/// A message to every teammate reaches more agents than the run can
/// count, and one to several agents reaches each of them.
#[test]
fn a_run_counts_the_agents_its_messages_reached() {
    let several = |message: Coordinated, agents: &[&str]| {
        let mut reading = message.step().reading.clone();
        reading.subagents = agents.iter().map(|agent| (*agent).to_owned()).collect();
        Coordinated::new(reading)
    };
    let readings: std::collections::HashMap<&str, Coordinated> = [
        ("m1", sent("*", "Main is green.")),
        ("m2", sent("docs-review", "Main is green.")),
        (
            "m3",
            several(sent("ui", "Rebase."), &["ui-tests", "packaging"]),
        ),
        ("m4", sent("triage", "Rebase.")),
    ]
    .into_iter()
    .collect();
    let coordinated = |item: &Item| readings.get(item.id.as_str());
    let items = vec![
        text("u1", Role::User, Phase::Final, false),
        command("m1", ToolStatus::Succeeded),
        command("m2", ToolStatus::Succeeded),
        command("c1", ToolStatus::Succeeded),
        command("m3", ToolStatus::Succeeded),
        command("m4", ToolStatus::Failed),
    ];
    let turns = group(&items, &unasked(), coordinated);
    assert_eq!(
        turns[1].summary,
        "Sent 2 messages to every teammate, docs-review: Main is green. · Queued"
    );
    assert!(
        turns[3]
            .summary
            .starts_with("Messaged 2 of 3 agents: Rebase."),
        "{}",
        turns[3].summary
    );
    // The tooltip says how each went.
    let run = MessageRun::of(
        turns[3].steps.iter().map(|placed| {
            let item = &items[placed.index];
            (item, coordinated(item).expect("a message").step())
        }),
        &|_| None,
    )
    .expect("a run of messages");
    let tip = run.tip();
    assert_eq!(tip.title(), "Messaged 2 of 3 agents");
    let row = |label: &str| {
        tip.detail_rows()
            .iter()
            .find(|row| row.label() == label)
            .unwrap_or_else(|| panic!("{label}: {}", tip.plain()))
    };
    assert_eq!(row("triage").value(), "Not sent");
    assert_eq!(row("triage").tone(), crate::interaction::TipTone::Warning);
    // A reason that opens with its state says it once.
    let queued = row("ui-tests, packaging");
    assert_eq!(queued.value(), "Queued");
    assert!(
        queued
            .detail_text()
            .is_some_and(|detail| detail.starts_with("for ")),
        "{}",
        tip.plain()
    );
    assert_eq!(tip.notes().last(), Some("Rebase."));
}

/// An edit to one file of the project.
fn edited(id: &str, status: ToolStatus) -> Item {
    Item {
        content: ItemContent::Changes {
            changes: vec![FileChange {
                lines: crate::chat::LineOrigin::File,
                path: "/project/src/a.rs".into(),
                kind: ChangeKind::Updated,
                diff: "+fn a() {}\n".into(),
                patch_too_large: false,
            }],
            status,
        },
        ..command(id, status)
    }
}

/// A shell command of `line`.
fn shell(id: &str, line: &str, status: ToolStatus) -> Item {
    launched(id, line, "", status)
}

/// Each group's key and the steps in it.
fn grouped(items: &[Item]) -> Vec<(String, Vec<usize>)> {
    group(items, &unasked(), plain)
        .iter()
        .map(|turn| (turn.key.clone(), steps(turn)))
        .collect()
}

/// Edits are drawn beneath their group's other steps, so a test that ran
/// after one read as having run before it.
#[test]
fn a_command_stands_beneath_the_edit_it_followed() {
    let items = [
        text("u1", Role::User, Phase::Final, false),
        edited("e1", ToolStatus::Succeeded),
        command("c1", ToolStatus::Failed),
        edited("e2", ToolStatus::Succeeded),
        command("c2", ToolStatus::Succeeded),
        command("c3", ToolStatus::Succeeded),
    ];
    let whole = [
        ("u1".to_owned(), vec![1]),
        ("c1".to_owned(), vec![2, 3]),
        ("c2".to_owned(), vec![4, 5]),
    ];
    assert_eq!(grouped(&items), whole);
    // Nothing already drawn changes its group as more arrives.
    for end in 1..items.len() {
        for (now, (key, members)) in grouped(&items[..end]).iter().zip(&whole) {
            assert_eq!(&now.0, key, "{end}");
            assert!(members.starts_with(&now.1), "{end}: {now:?}");
        }
    }
}

#[test]
fn looking_and_more_edits_stay_with_an_edit() {
    let mut read = command("r1", ToolStatus::Succeeded);
    if let ItemContent::Command { action, .. } = &mut read.content {
        *action = CommandAction::Read;
    }
    let items = [
        text("u1", Role::User, Phase::Final, false),
        edited("e1", ToolStatus::Succeeded),
        read,
        edited("e2", ToolStatus::Succeeded),
        shell("s1", "sed -n 1,80p src/a.rs", ToolStatus::Succeeded),
        edited("e3", ToolStatus::Succeeded),
        shell("s2", "rg -n needle src", ToolStatus::Running),
    ];
    assert_eq!(grouped(&items), [("u1".to_owned(), vec![1, 2, 3, 4, 5, 6])]);
}

/// A conversation with Claude, at work, whose commands arrive a few
/// characters at a time.
struct Writing;

impl<'c> Presented<'c> for Writing {
    fn coordinated(&self, _item: &Item) -> Option<&'c Coordinated> {
        None
    }
    fn working(&self) -> bool {
        true
    }
    fn being_written(&self, item: &Item) -> bool {
        item.being_written()
    }
}

/// The command `line` as Claude's adapter lists it before it is whole.
fn unfinished(id: &str, line: &str) -> Item {
    let mut item = shell(id, line, ToolStatus::Running);
    if let ItemContent::Command {
        working_directory, ..
    } = &mut item.content
    {
        working_directory.clear();
    }
    item
}

/// Whatever Claude has written of a command, a read or a test, it is drawn
/// once it is whole and never moves: not as it runs, nor once it ends. No
/// description is needed, so a long `make` has its row while it runs.
#[test]
fn a_command_being_written_is_drawn_once_where_it_stays() {
    let prompt = || text("u1", Role::User, Phase::Final, false);
    let groups = |item: Item| {
        let items = [prompt(), edited("e1", ToolStatus::Succeeded), item];
        let turns = group(&items, &unasked(), Writing);
        let last = turns.last().expect("a group");
        assert!(last.live, "the agent is at work there");
        (last.writing, turns.iter().map(steps).collect::<Vec<_>>())
    };
    let with_edit = vec![vec![1, 2]];
    let beneath = vec![vec![1], vec![2]];
    for (line, stays) in [
        ("cd /project && \\\ngrep -n foo src", &with_edit),
        ("2>/dev/null cat a.rs", &with_edit),
        ("make", &beneath),
        ("cat a.rs && cargo test", &beneath),
        ("cat > t.py <<'EOF'\nprint(1)\nEOF\npython t.py", &beneath),
    ] {
        for end in 0..=line.len() {
            assert_eq!(
                groups(unfinished("c1", &line[..end])),
                (true, vec![vec![1]]),
                "{line}: {end}"
            );
        }
        for status in [
            ToolStatus::Running,
            ToolStatus::Succeeded,
            ToolStatus::Failed,
            ToolStatus::Stopped,
        ] {
            let whole = groups(shell("c1", line, status));
            assert_eq!(whole, (false, stays.clone()), "{line}: {status:?}");
        }
    }
}

/// A message sent while Claude writes a command neither places the command
/// early nor moves it once it is whole.
#[test]
fn a_message_sent_meanwhile_leaves_a_command_being_written_out() {
    let groups = |item: Item| {
        let items = [
            text("u1", Role::User, Phase::Final, false),
            edited("e1", ToolStatus::Succeeded),
            item,
            text("u2", Role::User, Phase::Final, false),
        ];
        group(&items, &unasked(), Writing)
            .iter()
            .map(|turn| (turn.prompt.clone(), steps(turn)))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        groups(unfinished("c1", "cat a.rs")),
        [(vec![0], vec![1]), (vec![3], vec![])]
    );
    assert_eq!(
        groups(shell("c1", "cat a.rs", ToolStatus::Running)),
        [(vec![0], vec![1, 2]), (vec![3], vec![])]
    );
}

/// Only a command after an edit waits for its row, and only while the agent
/// is at work.
#[test]
fn a_command_being_written_has_its_row_where_its_place_is_known() {
    let first = [
        text("u1", Role::User, Phase::Final, false),
        unfinished("c1", "car"),
    ];
    assert_eq!(steps(&group(&first, &unasked(), Writing)[0]), [1]);
    let left = [
        text("u1", Role::User, Phase::Final, false),
        edited("e1", ToolStatus::Succeeded),
        unfinished("c1", "car"),
    ];
    assert_eq!(grouped(&left).len(), 2);
}

/// An agent can ask for an edit and a command at once. How the edit then
/// ends does not move the command.
#[test]
fn an_edit_ending_leaves_the_command_beneath_it_in_place() {
    let groups = |edit: Item| {
        grouped(&[
            text("u1", Role::User, Phase::Final, false),
            edit,
            timed(command("c1", ToolStatus::Running), 2_000, 2_000),
        ])
    };
    let apart = [("u1".to_owned(), vec![1]), ("c1".to_owned(), vec![2])];
    let call = |name: &str, status| Item {
        content: ItemContent::Tool {
            name: name.into(),
            input: "{}".into(),
            output: String::new(),
            status,
        },
        ..edited("e1", status)
    };
    // What Claude's adapter makes of an edit that failed.
    let failed = || call("Edit", ToolStatus::Failed);
    for edit in [
        edited("e1", ToolStatus::Running),
        edited("e1", ToolStatus::Succeeded),
        edited("e1", ToolStatus::Failed),
        edited("e1", ToolStatus::Denied),
        failed(),
        // Oh My Pi's is a call of its tool until it ends, and stays one if
        // it changed nothing.
        call("edit", ToolStatus::Running),
        call("edit", ToolStatus::Succeeded),
    ] {
        assert_eq!(groups(timed(edit.clone(), 1_000, 3_000)), apart, "{edit:?}");
    }
    // One that had ended by then has no card for the command to follow.
    for edit in [failed(), call("edit", ToolStatus::Succeeded)] {
        assert_eq!(
            groups(timed(edit, 1_000, 1_500)),
            [("u1".to_owned(), vec![1, 2])]
        );
    }
}

#[test]
fn thinking_between_an_edit_and_a_command_goes_with_the_command() {
    let items = [
        text("u1", Role::User, Phase::Final, false),
        timed(edited("e1", ToolStatus::Succeeded), 1_000, 2_000),
        thought("t1", "", 2_000, 7_000),
        thought("t2", "Now the tests.", 7_000, 8_000),
        timed(command("c1", ToolStatus::Succeeded), 8_000, 9_000),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(turns.len(), 2, "{turns:#?}");
    assert_eq!(steps(&turns[0]), [1]);
    assert!(pauses(&turns[0]).is_empty());
    assert_eq!(turns[0].working_for(u64::MAX), Some(1_000));
    assert_eq!(turns[1].key, "c1");
    assert_eq!(steps(&turns[1]), [3, 4]);
    assert_eq!(pauses(&turns[1]), [(0, 2, 5_000)]);
    assert_eq!(turns[1].working_for(u64::MAX), Some(7_000));
}

/// The launch's row, above the edit, already shows how it ended.
#[test]
fn a_notice_of_a_command_launched_before_an_edit_draws_no_row() {
    let items = [
        text("u1", Role::User, Phase::Final, false),
        launched("bg", "make docs", "Build docs", ToolStatus::Succeeded),
        edited("e1", ToolStatus::Succeeded),
        command("c1", ToolStatus::Succeeded),
        ended("notice", "Build docs · finished", "make docs"),
        command("c2", ToolStatus::Succeeded),
    ];
    assert_eq!(
        grouped(&items),
        [("u1".to_owned(), vec![1, 2]), ("c1".to_owned(), vec![3, 5])]
    );
}

#[test]
fn an_edit_and_the_command_after_it_fold_as_one_exchange() {
    let items = [
        text("u1", Role::User, Phase::Final, false),
        edited("e1", ToolStatus::Succeeded),
        command("c1", ToolStatus::Failed),
        text("a1", Role::Assistant, Phase::Final, false),
        text("u2", Role::User, Phase::Final, false),
    ];
    let turns = group(&items, &unasked(), plain);
    assert_eq!(turns.len(), 3, "{turns:#?}");
    let fold = |at: usize| turns[at].fold.as_ref().expect("a finished exchange");
    assert_eq!(fold(0).key, fold(1).key);
    let line = fold(0).line.as_ref().expect("the fold's line");
    assert_eq!(line.summary, "Edited a file, ran a command");
    assert_eq!(line.state().as_deref(), Some("1 failed"));
    assert!(fold(1).line.is_none());
    assert_eq!(fold(1).answer, Some(0));
}

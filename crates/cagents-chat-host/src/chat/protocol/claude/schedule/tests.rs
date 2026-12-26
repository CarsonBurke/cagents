//! The tracker on frames shaped as Claude Code 2.1.325 sends them, and the
//! adapter end to end on two recorded haiku sessions: `cron-2.1.325.jsonl`,
//! a job every minute created, run twice, listed and deleted, and
//! `wakeup-2.1.325.jsonl`, a one-time job and a wakeup that each ran once.

use super::*;
use crate::chat::{Command, Event};
use serde_json::json;

const MINUTE: u64 = 60_000;
/// A whole minute, so cron times fall on it in any zone with whole-quarter
/// offsets.
const NOW: u64 = 1_796_792_400_000;

fn create(tracker: &mut Tracker, call: &str, cron: &str, recurring: bool, result: Value, now: u64) {
    tracker.call(
        call,
        CREATE,
        &json!({"cron": cron, "prompt": "Reply with the word TICK only.", "recurring": recurring}),
    );
    tracker.result(call, false, &result, "", now, None);
}

fn every_minute(tracker: &mut Tracker) {
    // Created 0.8 s past the minute; Claude Code added 16.6 s of jitter.
    create(
        tracker,
        "toolu_create",
        "*/1 * * * *",
        true,
        json!({"id": "8dfac2d3", "humanSchedule": "Every minute", "recurring": true,
               "durable": false, "nextFireAt": (NOW + MINUTE + 16_638) as f64 + 0.2268}),
        NOW + 787,
    );
}

fn fire(tracker: &mut Tracker, source: &str, scheduled_for: Option<u64>, now: u64) -> Option<Item> {
    let mut frame = json!({"type": "command_lifecycle", "command_uuid": "5f5d5238",
                           "state": "started", "wakeup_source": source});
    if let Some(at) = scheduled_for {
        frame["scheduled_for"] = json!(at);
    }
    tracker.fired(&frame, now)
}

#[test]
fn a_recurring_job_is_tracked_from_its_creation_and_moves_on_when_it_fires() {
    let mut tracker = Tracker::default();
    every_minute(&mut tracker);
    let schedule = tracker
        .take_change()
        .expect("creating a job changes the schedule");
    let [job] = schedule.jobs.as_slice() else {
        panic!("one job: {schedule:?}");
    };
    assert_eq!(job.id, "8dfac2d3");
    assert_eq!(job.description, "Every minute");
    assert_eq!(job.prompt, "Reply with the word TICK only.");
    assert!(job.recurring && !job.durable);
    assert_eq!(job.next_at, Some(NOW + MINUTE + 16_638));
    assert_eq!(job.expires_at, Some(NOW + 787 + 7 * 24 * 60 * MINUTE));
    assert_eq!(tracker.take_change(), None);

    let notice = fire(&mut tracker, "schedule_wakeup", None, NOW + MINUTE + 16_700)
        .expect("a fired job is marked");
    assert_eq!(notice.id, "5f5d5238:0");
    assert!(matches!(
        &notice.content,
        ItemContent::Delivery { summary, body, .. }
            if summary == JOB_RAN && body == "Reply with the word TICK only."
    ));
    let schedule = tracker.take_change().expect("firing moves the job on");
    assert_eq!(schedule.jobs[0].next_at, Some(NOW + 2 * MINUTE + 16_638));
}

#[test]
fn a_late_fire_skips_the_times_a_busy_provider_let_pass() {
    let mut tracker = Tracker::default();
    every_minute(&mut tracker);
    fire(
        &mut tracker,
        "schedule_wakeup",
        None,
        NOW + 3 * MINUTE + 20_000,
    );
    assert_eq!(
        tracker.take_change().unwrap().jobs[0].next_at,
        Some(NOW + 4 * MINUTE + 16_638)
    );
}

#[test]
fn a_one_time_job_is_gone_once_it_has_run() {
    let mut tracker = Tracker::default();
    create(
        &mut tracker,
        "toolu_once",
        "* * * * *",
        false,
        json!({"id": "6b88664b", "humanSchedule": "Every minute", "recurring": false,
               "durable": false, "nextFireAt": NOW + MINUTE}),
        NOW + 29_865,
    );
    let created = tracker.take_change().unwrap();
    assert_eq!(created.jobs[0].expires_at, None);
    assert!(created.pending(NOW + MINUTE));
    fire(&mut tracker, "schedule_wakeup", None, NOW + MINUTE + 887);
    assert!(tracker.take_change().unwrap().is_empty());
}

#[test]
fn a_deleted_job_and_a_failed_call_leave_the_schedule_as_it_was() {
    let mut tracker = Tracker::default();
    every_minute(&mut tracker);
    tracker.take_change();
    tracker.call("toolu_failed", DELETE, &json!({"id": "8dfac2d3"}));
    tracker.result("toolu_failed", true, &Value::Null, "", NOW, None);
    assert_eq!(tracker.take_change(), None);
    tracker.call("toolu_delete", DELETE, &json!({"id": "8dfac2d3"}));
    tracker.result(
        "toolu_delete",
        false,
        &json!({"id": "8dfac2d3"}),
        "",
        NOW + MINUTE,
        None,
    );
    assert!(tracker.take_change().unwrap().is_empty());
}

/// A result that crosses a cron time on its way still dates the job from the
/// time Claude Code gave, not from when it arrived.
#[test]
fn a_jobs_jitter_is_read_from_its_own_time() {
    let mut tracker = Tracker::default();
    create(
        &mut tracker,
        "toolu_create",
        "* * * * *",
        true,
        json!({"id": "8dfac2d3", "recurring": true, "nextFireAt": NOW + 16_600}),
        NOW + 500,
    );
    assert_eq!(tracker.jitter.get("8dfac2d3"), Some(&16_600));
}

/// A result whose frame carries other blocks has no structured result of its
/// own; the text still names the job.
#[test]
fn a_job_is_known_from_its_results_text() {
    let mut tracker = Tracker::default();
    tracker.call(
        "toolu_create",
        CREATE,
        &json!({"cron": "*/10 * * * *", "prompt": "check CI", "recurring": true}),
    );
    tracker.result(
        "toolu_create",
        false,
        &Value::Null,
        "Scheduled recurring job 4cdd16d5 (Every 10 minutes). Session-only (not written to \
         disk, dies when Claude exits). Auto-expires after 7 days.",
        NOW,
        None,
    );
    let schedule = tracker.take_change().unwrap();
    assert_eq!(schedule.jobs[0].id, "4cdd16d5");
    assert_eq!(
        schedule.jobs[0].expires_at,
        Some(NOW + RECURRING_LIFETIME_MS)
    );
    assert_eq!(
        created_id("Scheduled one-shot task 6b88664b (Every minute). Next run: Dec 8 9:38pm."),
        Some("6b88664b")
    );
    assert_eq!(created_id("Error: invalid cron"), None);
}

#[test]
fn a_listing_is_the_whole_set_and_keeps_what_creation_said() {
    let mut tracker = Tracker::default();
    every_minute(&mut tracker);
    let expires_at = tracker.take_change().unwrap().jobs[0].expires_at;
    tracker.call("toolu_list", LIST, &json!({}));
    tracker.result(
        "toolu_list",
        false,
        &json!({"jobs": [
            {"id": "8dfac2d3", "cron": "*/1 * * * *", "humanSchedule": "Every minute",
             "prompt": "Reply with the word TICK only.", "recurring": true, "durable": false,
             "nextFireAt": (NOW + 3 * MINUTE + 16_638) as f64},
            {"id": "aaaa0001", "cron": "*/15 * * * *", "humanSchedule": "Every 15 minutes",
             "prompt": "check on the lead", "recurring": true, "durable": true,
             "nextFireAt": (NOW + 15 * MINUTE + 4_000) as f64}
        ]}),
        "",
        NOW + 2 * MINUTE + 30_000,
        None,
    );
    let schedule = tracker.take_change().unwrap();
    assert_eq!(schedule.jobs.len(), 2);
    assert_eq!(schedule.jobs[0].expires_at, expires_at);
    // One it never saw created expires no later than its lifetime from now.
    assert_eq!(
        schedule.jobs[1].expires_at,
        Some(NOW + 2 * MINUTE + 30_000 + RECURRING_LIFETIME_MS)
    );
    assert!(schedule.jobs[1].durable);

    // The listed job learned its jitter from the listing.
    tracker.call("toolu_drop", DELETE, &json!({"id": "8dfac2d3"}));
    tracker.result(
        "toolu_drop",
        false,
        &json!({"id": "8dfac2d3"}),
        "",
        NOW + 3 * MINUTE,
        None,
    );
    fire(
        &mut tracker,
        "schedule_wakeup",
        None,
        NOW + 15 * MINUTE + 4_100,
    );
    assert_eq!(
        tracker.take_change().unwrap().jobs[0].next_at,
        Some(NOW + 30 * MINUTE + 4_000)
    );

    tracker.call("toolu_empty", LIST, &json!({}));
    tracker.result(
        "toolu_empty",
        false,
        &json!({"jobs": []}),
        "",
        NOW + 16 * MINUTE,
        None,
    );
    assert!(tracker.take_change().unwrap().is_empty());
}

#[test]
fn a_wakeup_is_pending_until_its_own_fire_or_a_stop() {
    let mut tracker = Tracker::default();
    let at = NOW + 90_000;
    tracker.call(
        "toolu_wake",
        WAKEUP,
        &json!({"delaySeconds": 60, "reason": "check build",
                "prompt": "Reply WOKE only, and do not schedule again.", "noop": true}),
    );
    tracker.result(
        "toolu_wake",
        false,
        &json!({"scheduledFor": at, "clampedDelaySeconds": 60, "wasClamped": false}),
        "",
        NOW + 30_000,
        None,
    );
    let wakeup = tracker.take_change().unwrap().wakeup.unwrap();
    assert_eq!((wakeup.at, wakeup.reason.as_str()), (at, "check build"));

    // A fire of an older wakeup leaves the newer one pending.
    let notice = fire(&mut tracker, "loop_wakeup", Some(at - MINUTE), at - MINUTE).unwrap();
    assert!(
        matches!(&notice.content, ItemContent::Delivery { summary, .. } if summary == WAKEUP_RAN)
    );
    assert_eq!(tracker.take_change(), None);

    let notice = fire(&mut tracker, "loop_wakeup", Some(at), at + 600).unwrap();
    assert!(matches!(
        &notice.content,
        ItemContent::Delivery { body, .. } if body == "Reply WOKE only, and do not schedule again."
    ));
    assert!(tracker.take_change().unwrap().is_empty());

    tracker.call(
        "toolu_again",
        WAKEUP,
        &json!({"delaySeconds": 600, "reason": "r", "prompt": "<<autonomous-loop-dynamic>>"}),
    );
    tracker.result("toolu_again", false, &json!({}), "", at + MINUTE, None);
    assert_eq!(
        tracker.take_change().unwrap().wakeup.unwrap().at,
        at + MINUTE + 600_000
    );
    tracker.call("toolu_stop", WAKEUP, &json!({"stop": true}));
    tracker.result(
        "toolu_stop",
        false,
        &json!({"stopped": true, "cancelledWakeups": 1}),
        "",
        at + 2 * MINUTE,
        None,
    );
    assert!(tracker.take_change().unwrap().is_empty());
}

#[test]
fn an_ordinary_turn_is_not_a_scheduled_one() {
    let mut tracker = Tracker::default();
    assert_eq!(
        tracker.fired(&json!({"command_uuid": "x", "state": "started"}), NOW),
        None
    );
    assert_eq!(tracker.take_change(), None);
}

#[test]
fn a_transcript_marks_a_scheduled_prompt_as_its_notice() {
    let frame = json!({"type": "user", "isMeta": true, "turnOrigin": "scheduled",
                       "wakeupSource": "loop_wakeup", "uuid": "7d1f8de6",
                       "message": {"role": "user", "content": "<<autonomous-loop-dynamic>>"}});
    let Some(ItemContent::Delivery { summary, body, .. }) =
        recorded_notice(&frame, Some("<<autonomous-loop-dynamic>>".into()))
    else {
        panic!("a scheduled prompt is a notice");
    };
    assert_eq!(
        (summary.as_str(), body.as_str()),
        (WAKEUP_RAN, "Continue the task on its own")
    );
    assert_eq!(recorded_notice(&json!({"isMeta": true}), None), None);
}

#[test]
fn a_resume_publishes_only_its_own_unexpired_durable_jobs_before_the_next_prompt() {
    use crate::chat::protocol::Adapter;

    const SESSION: &str = "00000000-0000-4000-8000-000000000001";
    let project = tempfile::tempdir().unwrap();
    let cwd = project.path();
    let directory = cwd.join(".claude");
    std::fs::create_dir(&directory).unwrap();
    let own = json!({
        "id": "bdbf8078",
        "cron": "*/10 * * * *",
        "prompt": "Check the build",
        "createdAt": NOW - MINUTE,
        "recurring": true,
        "createdBySessionId": SESSION,
        "createdInProject": cwd,
    });
    let task = |id: &str, fields: Value| {
        let mut task = own.clone();
        task["id"] = json!(id);
        task.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        task
    };
    let store = json!({"tasks": [
        own.clone(),
        task("aaaaaaaa", json!({"createdBySessionId": "00000000-0000-4000-8000-000000000002"})),
        task("bbbbbbbb", json!({"createdInProject": "/another/worktree"})),
        task("cccccccc", json!({"createdAt": NOW - RECURRING_LIFETIME_MS})),
        task("dddddddd", json!({"recurring": false, "cron": "* * * * *", "createdAt": NOW - 2 * MINUTE})),
    ]});
    let path = directory.join("scheduled_tasks.json");
    std::fs::write(&path, store.to_string()).unwrap();

    let mut adapter = super::super::Claude {
        session_id: Some(SESSION.into()),
        cwd: cwd.to_owned(),
        restore_durable_schedule: true,
        schedule: Tracker {
            clock: Some(NOW),
            ..Tracker::default()
        },
        ..Default::default()
    };
    let initial = adapter.initialize().unwrap();
    let events = adapter
        .receive(json!({"type":"control_response","response":{
            "subtype":"success","request_id":initial.writes[0]["request_id"],"response":{}
        }}))
        .unwrap()
        .events;
    let job = events
        .iter()
        .find_map(|event| match event {
            chat::Event::Schedule(Schedule {
                jobs, wakeup: None, ..
            }) => match jobs.as_slice() {
                [job] => Some(job),
                _ => panic!("only the resumed session's live job belongs in this schedule"),
            },
            _ => None,
        })
        .expect("the initialize reply should publish the restored schedule");
    assert_eq!(job.id, "bdbf8078");
    assert_eq!(job.prompt, "Check the build");
    assert!(job.durable);
    assert_eq!(job.next_at, None);
    assert_eq!(job.expires_at, Some(NOW - MINUTE + RECURRING_LIFETIME_MS));

    adapter.schedule.call("list", LIST, &json!({}));
    adapter.schedule.result(
        "list",
        false,
        &json!({"jobs":[
            {"id":"bdbf8078","cron":"*/10 * * * *","prompt":"Check the build",
             "recurring":true,"nextFireAt": NOW + MINUTE},
            {"id":"aaaaaaaa","cron":"*/10 * * * *","prompt":"Another conversation’s build",
             "recurring":true,"nextFireAt": NOW + MINUTE},
            {"id":"a3a3a3a3","cron":"*/5 * * * *","prompt":"Session-only job",
             "recurring":true,"durable":false,"nextFireAt": NOW + 2 * MINUTE}
        ]}),
        "",
        NOW,
        Some((cwd, SESSION)),
    );
    let listed = adapter.schedule.take_change().unwrap();
    let ids: Vec<_> = listed.jobs.iter().map(|job| job.id.as_str()).collect();
    assert_eq!(ids, ["bdbf8078", "a3a3a3a3"]);
    assert!(listed.jobs[0].durable);
    assert_eq!(listed.jobs[0].expires_at, job.expires_at);
    assert_eq!(listed.jobs[0].next_at, Some(NOW + MINUTE));
}

#[test]
fn the_durable_store_does_not_follow_a_link() {
    let project = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(external.path(), project.path().join(".claude")).unwrap();
    std::fs::write(
        external.path().join("scheduled_tasks.json"),
        r#"{"tasks":[]}"#,
    )
    .unwrap();
    assert!(durable_jobs(project.path(), "00000000-0000-4000-8000-000000000001", NOW).is_none());
}

/// Feeds a recorded stream to the adapter at the times its frames were
/// written, and returns the schedules it reported and the notices of the
/// runs it saw start.
fn replay(recording: &str) -> (Vec<Schedule>, Vec<Item>) {
    use crate::chat::protocol::Adapter;
    let mut claude = super::super::Claude::default();
    let mut schedules = Vec::new();
    let mut ran = Vec::new();
    for line in recording.lines() {
        let frame: Value = serde_json::from_str(line).unwrap();
        // A frame without a time of its own came right after the last one.
        if let Some(at) = frame["timestamp"].as_str() {
            let at = at.parse::<jiff::Timestamp>().unwrap();
            claude.schedule.clock = Some(at.as_millisecond() as u64);
        }
        for event in claude.receive(frame).unwrap().events {
            match event {
                crate::chat::Event::Schedule(schedule) => schedules.push(schedule),
                crate::chat::Event::Item(
                    item @ Item {
                        content: ItemContent::Delivery { .. },
                        ..
                    },
                ) => ran.push(item),
                _ => {}
            }
        }
    }
    (schedules, ran)
}

/// The adapter end to end, on what Claude Code 2.1.325 streamed for a job
/// asked to run every minute: created, run twice while idle, then listed and
/// deleted.
#[test]
fn a_recorded_session_shows_its_job_from_creation_to_deletion() {
    let (schedules, ran) = replay(include_str!("cron-2.1.325.jsonl"));
    let ran = ran.into_iter().map(|item| item.id).collect::<Vec<_>>();
    let created = &schedules[0];
    assert!(created.wakeup.is_none());
    let [job] = created.jobs.as_slice() else {
        panic!("one job: {created:?}")
    };
    assert_eq!(
        (job.id.as_str(), job.cron.as_str(), job.description.as_str()),
        ("8dfac2d3", "*/1 * * * *", "Every minute")
    );
    assert!(job.recurring && !job.durable && job.next_at.is_some());
    assert_eq!(job.prompt, "Reply with the word TICK only.");
    // Each run is told apart by the command that carried it.
    assert_eq!(
        ran,
        [
            "5f5d5238-3b49-446f-91c5-227ee8b0d950:0",
            "899d149e-4e3c-4d36-8782-ad2cd35be1f4:0"
        ]
    );
    assert!(schedules.last().unwrap().is_empty());
}

/// The adapter end to end, on what Claude Code 2.1.325 streamed for a
/// one-time job and a wakeup made in one turn, each of which ran once while
/// idle.
#[test]
fn a_recorded_session_shows_a_one_time_job_and_a_wakeup_until_each_runs() {
    let (schedules, ran) = replay(include_str!("wakeup-2.1.325.jsonl"));
    let ran = ran
        .into_iter()
        .map(|item| match item.content {
            ItemContent::Delivery { summary, body, .. } => (item.id, item.role, summary, body),
            content => panic!("a notice: {content:?}"),
        })
        .collect::<Vec<_>>();
    let both = schedules
        .iter()
        .find(|schedule| !schedule.jobs.is_empty() && schedule.wakeup.is_some())
        .expect("the job and the wakeup are pending together");
    let job = &both.jobs[0];
    assert_eq!((job.id.as_str(), job.recurring), ("6b88664b", false));
    assert_eq!(job.next_at, Some(1_796_791_080_000));
    let wakeup = both.wakeup.as_ref().unwrap();
    assert_eq!(
        (wakeup.at, wakeup.reason.as_str()),
        (1_796_791_140_000, "check build")
    );
    assert_eq!(
        ran,
        [
            (
                "8a2163cc-e361-4bae-bc57-755f3c555542:0".to_owned(),
                Role::User,
                JOB_RAN.to_owned(),
                "Reply ONESHOT only.".to_owned()
            ),
            (
                "7d1f8de6-455d-4422-96b8-5fdd2493e74c:0".to_owned(),
                Role::User,
                WAKEUP_RAN.to_owned(),
                "Reply WOKE only, and do not schedule again.".to_owned()
            ),
        ]
    );
    assert!(schedules.last().unwrap().is_empty());
}

#[test]
fn claude_code_is_given_cagents_scheduling_tools_in_place_of_its_own() {
    let arguments = super::super::schedule_tool_arguments(std::path::Path::new("/opt/c a/cagents"));
    let [disallow, c1, c2, c3, c4, mcp, config, allow, a1, a2, a3, a4] = arguments.as_slice()
    else {
        panic!("{arguments:?}");
    };
    assert_eq!(disallow, "--disallowedTools");
    assert_eq!(
        [c1, c2, c3, c4].map(String::as_str),
        ["CronCreate", "CronDelete", "CronList", "ScheduleWakeup"]
    );
    assert_eq!(mcp, "--mcp-config");
    let config: Value = serde_json::from_str(config).unwrap();
    assert_eq!(
        config,
        json!({"mcpServers": {"cagents": {"type": "stdio", "command": "/opt/c a/cagents",
                                          "args": ["--cagents-schedule-tools"]}}})
    );
    assert_eq!(allow, "--allowedTools");
    assert_eq!(
        [a1, a2, a3, a4].map(String::as_str),
        [
            "mcp__cagents__CronCreate",
            "mcp__cagents__CronDelete",
            "mcp__cagents__CronList",
            "mcp__cagents__ScheduleWakeup"
        ]
    );
}

#[test]
fn a_run_cagents_starts_on_schedule_is_a_notice_and_starts_the_turn() {
    use crate::chat::protocol::Adapter;
    let run = |owned: bool, wakeup: bool| {
        let mut claude = super::super::Claude {
            ready: true,
            owned_schedule: owned,
            ..Default::default()
        };
        let step = claude.command(Command::RunScheduled {
            prompt: "Reply with TICK.".into(),
            wakeup,
        });
        (claude, step)
    };
    assert_eq!(
        run(false, false).1.err().as_deref(),
        Some(chat::SCHEDULE_UNOWNED)
    );
    for (wakeup, fired, summary) in [
        (false, chat::schedule::Fired::Job, JOB_RAN),
        (true, chat::schedule::Fired::Wakeup, WAKEUP_RAN),
    ] {
        let (claude, step) = run(true, wakeup);
        let step = step.unwrap();
        let [frame] = step.writes.as_slice() else {
            panic!("{:?}", step.writes);
        };
        assert_eq!(frame["message"]["content"][0]["text"], "Reply with TICK.");
        assert_eq!(
            chat::schedule::Fired::of_id(frame["uuid"].as_str().unwrap()),
            Some(fired)
        );
        assert!(step.events.iter().any(|event| matches!(
            event,
            Event::Item(Item { content: ItemContent::Delivery { summary: s, body, .. }, .. })
                if s == summary && body == "Reply with TICK."
        )));
        assert!(step.events.contains(&Event::TurnStarted));
        assert!(claude.capabilities().stops_schedule);
        // Claude Code's echo of it reads the same.
        assert_eq!(
            fired_notice(frame, Some("Reply with TICK.".into())),
            Some(ItemContent::Delivery {
                kind: DeliveryKind::Notice,
                from: String::new(),
                sender: String::new(),
                summary: summary.into(),
                body: "Reply with TICK.".into(),
            })
        );
    }
    let mut person = json!({"type": "user", "uuid": uuid::Uuid::new_v4().to_string()});
    assert_eq!(fired_notice(&person, Some("hi".into())), None);
    person["uuid"] = json!("not a uuid");
    assert_eq!(fired_notice(&person, Some("hi".into())), None);
}

#[test]
fn only_cagents_shows_or_stops_a_schedule_it_keeps() {
    use crate::chat::protocol::Adapter;
    let mut claude = super::super::Claude {
        ready: true,
        owned_schedule: true,
        ..Default::default()
    };
    assert!(
        claude
            .command(Command::StopScheduled(chat::schedule::Stop::All))
            .is_err()
    );
    assert!(
        claude
            .command(Command::ShowSchedule(Schedule::default()))
            .is_err()
    );
}

#[test]
fn a_job_claude_worded_no_schedule_for_says_when_it_ran() {
    let job = |cron: &str| ScheduledJob {
        cron: cron.into(),
        prompt: "Check the build".into(),
        recurring: true,
        ..Default::default()
    };
    let schedule = Schedule {
        // No plain words are right for the second: it runs at :00 and :45.
        jobs: vec![job("*/10 * * * *"), job("*/45 * * * *")],
        ..Default::default()
    };
    assert_eq!(
        described(&schedule, NOW, |_| true),
        [
            "Every 10 min: Check the build",
            "*/45 * * * *: Check the build",
        ]
    );
}

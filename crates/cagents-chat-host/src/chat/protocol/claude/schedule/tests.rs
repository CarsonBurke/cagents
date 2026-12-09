//! Frames as Claude Code 2.1.325 sent them in stream-json, with a haiku
//! session asked to schedule a job every minute, a one-time job and a wakeup.

use super::*;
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
    tracker.result(call, false, &result, now);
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
    tracker.result("toolu_failed", true, &Value::Null, NOW);
    assert_eq!(tracker.take_change(), None);
    tracker.call("toolu_delete", DELETE, &json!({"id": "8dfac2d3"}));
    tracker.result(
        "toolu_delete",
        false,
        &json!({"id": "8dfac2d3"}),
        NOW + MINUTE,
    );
    assert!(tracker.take_change().unwrap().is_empty());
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
        NOW + 2 * MINUTE + 30_000,
    );
    let schedule = tracker.take_change().unwrap();
    assert_eq!(schedule.jobs.len(), 2);
    assert_eq!(schedule.jobs[0].expires_at, expires_at);
    assert_eq!(schedule.jobs[1].expires_at, None);
    assert!(schedule.jobs[1].durable);

    // The listed job learned its jitter from the listing.
    tracker.call("toolu_drop", DELETE, &json!({"id": "8dfac2d3"}));
    tracker.result(
        "toolu_drop",
        false,
        &json!({"id": "8dfac2d3"}),
        NOW + 3 * MINUTE,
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
        NOW + 16 * MINUTE,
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
        NOW + 30_000,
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
    tracker.result("toolu_again", false, &json!({}), at + MINUTE);
    assert_eq!(
        tracker.take_change().unwrap().wakeup.unwrap().at,
        at + MINUTE + 600_000
    );
    tracker.call("toolu_stop", WAKEUP, &json!({"stop": true}));
    tracker.result(
        "toolu_stop",
        false,
        &json!({"stopped": true, "cancelledWakeups": 1}),
        at + 2 * MINUTE,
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

/// The adapter end to end, on what Claude Code 2.1.325 streamed for a job
/// asked to run every minute: created, run twice while idle, then listed and
/// deleted.
#[test]
fn a_recorded_session_shows_its_job_from_creation_to_deletion() {
    use crate::chat::protocol::Adapter;
    let mut claude = super::super::Claude::default();
    let mut schedules = Vec::new();
    let mut ran = Vec::new();
    for line in include_str!("cron-2.1.325.jsonl").lines() {
        let step = claude.receive(serde_json::from_str(line).unwrap()).unwrap();
        for event in step.events {
            match event {
                crate::chat::Event::Schedule(schedule) => schedules.push(schedule),
                crate::chat::Event::Item(Item {
                    id,
                    content: ItemContent::Delivery { summary, .. },
                    ..
                }) if summary == JOB_RAN => ran.push(id),
                _ => {}
            }
        }
    }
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

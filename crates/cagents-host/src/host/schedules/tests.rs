use super::*;

const MINUTE: u64 = 60_000;
/// 2026-03-09T09:00:00Z.
const NOW: u64 = 1_773_046_800_000;

fn create(schedule: &mut Schedule, cron: &str, recurring: bool) -> ScheduledJob {
    match apply(
        schedule,
        Request::Create {
            cron: cron.into(),
            prompt: "check the build".into(),
            recurring,
        },
        NOW,
    )
    .unwrap()
    {
        Outcome::Created(job) => job,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_created_job_is_described_and_runs_next_at_its_time() {
    let mut schedule = Schedule::default();
    let job = create(&mut schedule, "*/5  * * * *", true);
    assert_eq!(job.cron, "*/5 * * * *");
    assert_eq!(job.description, "Every 5 minutes");
    assert_eq!(job.id.len(), 8);
    assert!(!job.durable);
    let next = job.next_at.unwrap();
    assert!(next > NOW && next <= NOW + 5 * MINUTE);
    assert_eq!(job.expires_at, Some(NOW + RECURRING_LIFETIME_MS));
    assert_eq!(schedule.jobs, vec![job.clone()]);

    let once = create(&mut schedule, "0 0 1 1 *", false);
    assert_eq!(once.expires_at, None);
    assert_ne!(once.id, job.id);
}

#[test]
fn a_create_refuses_what_it_cannot_run() {
    let mut schedule = Schedule::default();
    for (cron, prompt) in [
        ("* * * *", "x"),
        ("61 * * * *", "x"),
        ("* * * * *", "  "),
        ("* * * * *", &"x".repeat(MAX_PROMPT_BYTES + 1)),
    ] {
        let request = Request::Create {
            cron: cron.into(),
            prompt: prompt.to_owned(),
            recurring: true,
        };
        assert!(apply(&mut schedule, request, NOW).is_err(), "{cron}");
    }
    assert!(schedule.is_empty());
    for _ in 0..MAX_JOBS {
        create(&mut schedule, "* * * * *", true);
    }
    let request = Request::Create {
        cron: "* * * * *".into(),
        prompt: "x".into(),
        recurring: true,
    };
    assert!(apply(&mut schedule, request, NOW).is_err());
}

#[test]
fn a_delete_names_a_job_the_schedule_has() {
    let mut schedule = Schedule::default();
    let job = create(&mut schedule, "* * * * *", true);
    let missing = apply(&mut schedule, Request::Delete { id: "nope".into() }, NOW);
    assert_eq!(missing, Err("No scheduled job with id 'nope'".into()));
    assert_eq!(
        apply(&mut schedule, Request::Delete { id: job.id.clone() }, NOW),
        Ok(Outcome::Deleted { id: job.id })
    );
    assert!(schedule.is_empty());
}

#[test]
fn a_wakeup_is_clamped_and_replaces_the_last() {
    let mut schedule = Schedule::default();
    let wake = |schedule: &mut Schedule, seconds| {
        apply(
            schedule,
            Request::Wakeup {
                seconds,
                reason: "watching CI".into(),
                prompt: "/loop check CI".into(),
            },
            NOW,
        )
        .unwrap()
    };
    let Outcome::Woken { wakeup, requested } = wake(&mut schedule, 5) else {
        panic!()
    };
    assert_eq!((wakeup.at, requested), (NOW + MINUTE, 5));
    let Outcome::Woken { wakeup, .. } = wake(&mut schedule, 99_999) else {
        panic!()
    };
    assert_eq!(wakeup.at, NOW + 60 * MINUTE);
    assert_eq!(schedule.wakeup, Some(wakeup));
    assert_eq!(
        apply(&mut schedule, Request::StopWakeup, NOW),
        Ok(Outcome::WakeupStopped { pending: true })
    );
    assert_eq!(
        apply(&mut schedule, Request::StopWakeup, NOW),
        Ok(Outcome::WakeupStopped { pending: false })
    );
}

#[test]
fn the_earliest_due_item_runs_first_and_then_moves_on() {
    let mut schedule = Schedule::default();
    let recurring = create(&mut schedule, "* * * * *", true);
    let once = create(&mut schedule, "* * * * *", false);
    schedule.jobs[1].next_at = Some(NOW - MINUTE);
    schedule.wakeup = Some(Wakeup {
        at: NOW - 30_000,
        reason: "r".into(),
        prompt: "p".into(),
    });
    assert_eq!(due(&schedule, NOW), Some(Item::Job(once.id.clone())));
    ran(&mut schedule, &Item::Job(once.id), NOW);
    assert_eq!(schedule.jobs, vec![recurring.clone()]);
    let wakeup = Item::Wakeup(NOW - 30_000);
    assert_eq!(due(&schedule, NOW), Some(wakeup.clone()));
    assert_eq!(wakeup.prompt(&schedule), Some("p"));
    ran(&mut schedule, &wakeup, NOW);
    assert_eq!(schedule.wakeup, None);
    assert_eq!(due(&schedule, NOW), None);

    let at = recurring.next_at.unwrap();
    assert_eq!(due(&schedule, at), Some(Item::Job(recurring.id.clone())));
    ran(&mut schedule, &Item::Job(recurring.id), at);
    assert_eq!(schedule.jobs[0].next_at, Some(at + MINUTE));
}

#[test]
fn a_wakeup_set_again_while_one_ran_is_kept() {
    let mut schedule = Schedule {
        wakeup: Some(Wakeup {
            at: NOW + MINUTE,
            reason: "r".into(),
            prompt: "p".into(),
        }),
        ..Schedule::default()
    };
    ran(&mut schedule, &Item::Wakeup(NOW), NOW);
    assert!(schedule.wakeup.is_some());
    ran(&mut schedule, &Item::Job("gone".into()), NOW);
    assert!(schedule.jobs.is_empty());
}

#[test]
fn a_loop_stopped_mid_turn_is_not_scheduled_again_by_that_turn() {
    let wakeup = Request::Wakeup {
        seconds: 60,
        reason: "r".into(),
        prompt: "p".into(),
    };
    let create = Request::Create {
        cron: "* * * * *".into(),
        prompt: "p".into(),
        recurring: true,
    };
    let held = Held::of(&Stop::Wakeup);
    assert!(held.refuses(&wakeup) && !held.refuses(&create));
    assert!(!held.refuses(&Request::List) && !held.refuses(&Request::StopWakeup));
    let held = Held::of(&Stop::All);
    assert!(held.refuses(&wakeup) && held.refuses(&create));
    assert_eq!(Held::of(&Stop::Job("x".into())), Held::default());
}

#[test]
fn a_schedule_that_cannot_be_saved_is_still_kept() {
    let mut work = Work {
        store: Store::in_memory(),
        schedules: BTreeMap::new(),
        shown: HashMap::new(),
        refused: HashMap::new(),
        lineages: HashMap::new(),
        held: HashMap::new(),
    };
    work.store.break_for_test();
    let lineage = Lineage(TerminalId::new());
    let mut schedule = Schedule::default();
    create(&mut schedule, "* * * * *", true);
    work.save(lineage, schedule.clone());
    assert_eq!(work.schedules.get(&lineage), Some(&schedule));
    work.save(lineage, Schedule::default());
    assert!(work.schedules.is_empty());
}

#[test]
fn what_cannot_run_anymore_is_dropped_and_missed_runs_roll_forward() {
    let mut schedule = Schedule::default();
    let recurring = create(&mut schedule, "* * * * *", true);
    create(&mut schedule, "* * * * *", false);
    schedule.wakeup = Some(Wakeup {
        at: NOW,
        reason: "r".into(),
        prompt: "p".into(),
    });
    let late = NOW + chat::schedule::LAPSE_MS + 2 * MINUTE;
    prune(&mut schedule, late);
    assert_eq!(schedule.jobs.len(), 1);
    assert_eq!(schedule.wakeup, None);
    roll_forward(&mut schedule, late);
    let next = schedule.jobs[0].next_at.unwrap();
    assert!(next > late && next <= late + MINUTE);

    prune(&mut schedule, recurring.expires_at.unwrap());
    assert!(schedule.is_empty());
}

#[test]
fn the_store_keeps_each_lineages_schedule_until_it_is_empty() {
    let store = Store::in_memory();
    let lineage = Lineage(TerminalId::new());
    let mut schedule = Schedule::default();
    create(&mut schedule, "*/10 * * * *", true);
    store.save(lineage, &schedule).unwrap();
    assert_eq!(store.load().unwrap(), BTreeMap::from([(lineage, schedule)]));
    store.remove(lineage).unwrap();
    assert!(store.load().unwrap().is_empty());
}

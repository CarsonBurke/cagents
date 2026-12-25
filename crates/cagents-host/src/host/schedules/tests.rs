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
    assert_eq!(job.description, "Every 5 min");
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
fn saving_a_schedule_preserves_unknown_fields_from_a_newer_release() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("schedules.sqlite3");
    let store = store::Store::open(&path).unwrap();
    let lineage = Lineage(TerminalId::new());
    let mut schedule = Schedule::default();
    create(&mut schedule, "*/5 * * * *", true);
    store.save(lineage, &schedule).unwrap();

    // Simulate a newer release storing an unknown field in the schedule record.
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute(
        "UPDATE schedules SET record = json_set(record, '$.future_field', 'from-0.2.21')",
        [],
    )
    .unwrap();

    create(&mut schedule, "0 0 1 1 *", false);
    store.save(lineage, &schedule).unwrap();

    let raw: String = db
        .query_row("SELECT record FROM schedules", [], |row| row.get(0))
        .unwrap();
    let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(json["future_field"], "from-0.2.21");
    assert_eq!(json["jobs"].as_array().unwrap().len(), 2);
}

#[test]
fn a_job_is_described_by_when_it_really_runs() {
    let mut schedule = Schedule::default();
    for (cron, recurring, description) in [
        // Minutes 0 and 45, not every 45 minutes.
        ("*/45 * * * *", true, "*/45 * * * *"),
        ("*/90 * * * *", true, "Every hour"),
        ("0 */5 * * *", true, "0 */5 * * *"),
        ("0 */2 * * *", true, "Every 2 h"),
        ("30 14 * * *", false, "30 14 * * *"),
    ] {
        let job = create(&mut schedule, cron, recurring);
        assert_eq!(job.description, description, "{cron}");
    }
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
        missed: false,
    });
    assert_eq!(
        due(&schedule, NOW),
        Some((Item::Job(once.id.clone()), NOW - MINUTE))
    );
    ran(&mut schedule, &Item::Job(once.id), NOW);
    assert_eq!(schedule.jobs, vec![recurring.clone()]);
    let wakeup = Item::Wakeup(NOW - 30_000);
    assert_eq!(due(&schedule, NOW), Some((wakeup.clone(), NOW - 30_000)));
    assert_eq!(wakeup.prompt(&schedule), Some("p"));
    ran(&mut schedule, &wakeup, NOW);
    assert_eq!(schedule.wakeup, None);
    assert_eq!(due(&schedule, NOW), None);

    let at = recurring.next_at.unwrap();
    assert_eq!(
        due(&schedule, at),
        Some((Item::Job(recurring.id.clone()), at))
    );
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
            missed: false,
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
    let other = Request::Create {
        cron: "* * * * *".into(),
        prompt: "something else".into(),
        recurring: true,
    };
    let mut schedule = Schedule::default();
    let job = apply(
        &mut schedule,
        Request::Create {
            cron: "* * * * *".into(),
            prompt: " p ".into(),
            recurring: true,
        },
        NOW,
    )
    .unwrap();
    let Outcome::Created(job) = job else {
        panic!("{job:?}")
    };

    let turn = |generation, scheduled| chat::runtime::TurnState {
        generation,
        scheduled,
        running: true,
        outcome: None,
    };
    let mut held = Held::default();
    held.add_running(3, StoppedItems::of(&Stop::Wakeup, &schedule));
    assert!(held.refuses(&wakeup, turn(3, Some(false))));
    assert!(!held.refuses(&create, turn(3, Some(false))));
    assert!(!held.refuses(&Request::List, turn(3, Some(false))));
    assert!(!held.refuses(&Request::StopWakeup, turn(3, Some(false))));
    // The next turn, one the person starts after the Stop, may.
    assert!(!held.refuses(&wakeup, turn(4, Some(false))));

    let mut held = Held::default();
    held.add_running(3, StoppedItems::of(&Stop::All, &schedule));
    assert!(held.refuses(&wakeup, turn(2, Some(false))));
    assert!(held.refuses(&create, turn(3, Some(false))));
    // Something the person asks for in that turn is still scheduled.
    assert!(!held.refuses(&other, turn(3, Some(false))));
    assert!(!held.refuses(&create, turn(4, Some(false))));

    let mut job_held = Held::default();
    job_held.add_running(7, StoppedItems::of(&Stop::Job(job.id.clone()), &schedule));
    assert!(!job_held.refuses(&wakeup, turn(7, Some(false))));
    assert!(job_held.refuses(&create, turn(7, Some(false))));
    held.add_running(7, StoppedItems::of(&Stop::Job(job.id), &schedule));
    assert_eq!(
        held.running,
        Some(HeldTurn {
            through: 7,
            items: StoppedItems {
                wakeup: false,
                jobs: vec!["p".to_owned()],
            },
        })
    );
    assert!(StoppedItems::of(&Stop::Job("x".into()), &schedule).is_empty());

    // A handover hold applies only to the scheduled run's turn, never to a
    // turn the person started, and an old helper (scheduled: None) stays
    // conservative until the run is refused.
    let mut handover = Held::default();
    handover.add_starting(3, StoppedItems::of(&Stop::All, &schedule));
    assert!(!handover.refuses(&wakeup, turn(4, Some(false))));
    assert!(!handover.refuses(&create, turn(4, Some(false))));
    assert!(handover.refuses(&wakeup, turn(4, Some(true))));
    assert!(handover.refuses(&create, turn(4, Some(true))));
    // Even if the person ran turn 4 in between and the delayed scheduled run
    // starts turn 5 before confirm_started runs, After(3) still refuses turn 5.
    assert!(handover.refuses(&wakeup, turn(5, Some(true))));
    assert!(handover.refuses(&wakeup, turn(4, None)));
    assert!(!handover.refuses(&wakeup, turn(5, None)));

    let mut old_helper_refused = handover.clone();
    old_helper_refused.release_starting(3);
    assert!(old_helper_refused.is_empty());
    assert!(!old_helper_refused.refuses(&wakeup, turn(4, None)));

    // Observing the person's turn does not confirm or drop After(3).
    handover.confirm_started(3, turn(4, Some(false)));
    assert!(handover.refuses(&wakeup, turn(5, Some(true))));

    handover.confirm_started(3, turn(4, None));
    assert!(handover.refuses(&wakeup, turn(4, None)));
    assert!(!handover.refuses(&wakeup, turn(5, None)));
    assert!(!handover.refuses(&wakeup, turn(5, Some(true))));

    // An out-of-order older add_running never merges into a newer turn's hold.
    let mut running = Held::default();
    running.add_running(5, StoppedItems::of(&Stop::Wakeup, &schedule));
    running.add_running(4, StoppedItems::of(&Stop::All, &schedule));
    assert!(!running.refuses(&create, turn(5, Some(false))));
    assert!(running.refuses(&wakeup, turn(5, Some(false))));

    // Pruning a bound Turn(4) drops it if a replacement actor starts at 0.
    let mut bound = Held::default();
    bound.add_starting(3, StoppedItems::of(&Stop::Wakeup, &schedule));
    bound.confirm_started(3, turn(4, Some(true)));
    bound.prune(turn(0, Some(false)), false);
    assert!(bound.is_empty());
}

#[test]
fn a_schedule_that_cannot_be_saved_is_kept_and_saved_later() {
    let mut work = Work {
        store: Store::in_memory(),
        schedules: BTreeMap::new(),
        unsaved: BTreeSet::new(),
        shown: HashMap::new(),
        run_refused: HashMap::new(),
        show_refused: HashMap::new(),
        lineages: HashMap::new(),
        firing: HashMap::new(),
        loops: HashMap::new(),
        held: HashMap::new(),
        exited: HashMap::new(),
        had_network: false,
        network_by: Instant::now(),
    };
    let lineage = Lineage(TerminalId::new());
    let stopped = Lineage(TerminalId::new());
    let mut schedule = Schedule::default();
    create(&mut schedule, "* * * * *", true);
    work.save(stopped, schedule.clone());
    work.store.break_for_test();
    work.save(stopped, Schedule::default());
    work.save(lineage, schedule.clone());
    let kept = Schedule {
        kept: true,
        ..schedule
    };
    assert_eq!(work.schedules.get(&lineage), Some(&kept));
    work.save_again();
    assert_eq!(work.unsaved, BTreeSet::from([lineage, stopped]));

    // What was stopped meanwhile doesn't come back with a restart.
    work.store.mend_for_test();
    work.save_again();
    assert!(work.unsaved.is_empty());
    assert_eq!(
        work.store.load().unwrap(),
        BTreeMap::from([(lineage, kept)])
    );
    work.save(lineage, Schedule::default());
    assert!(work.schedules.is_empty());
}

/// A one-time job and the wakeup wait for their conversation however late
/// it is; only a recurring job ends by itself, as it expires.
#[test]
fn only_an_expired_job_is_dropped_and_missed_runs_roll_forward() {
    let mut schedule = Schedule::default();
    let recurring = create(&mut schedule, "* * * * *", true);
    let once = create(&mut schedule, "* * * * *", false);
    schedule.wakeup = Some(Wakeup {
        at: NOW,
        reason: "r".into(),
        prompt: "p".into(),
        missed: false,
    });
    let late = NOW + chat::schedule::LAPSE_MS + 2 * MINUTE;
    prune(&mut schedule, late);
    assert_eq!(schedule.jobs.len(), 2);
    assert!(schedule.wakeup.is_some());
    roll_forward(&mut schedule, late);
    let next = schedule.jobs[0].next_at.unwrap();
    assert!(next > late && next <= late + MINUTE);
    assert_eq!(schedule.jobs[1], once);

    prune(&mut schedule, recurring.expires_at.unwrap());
    assert_eq!(schedule.jobs, [once]);
    assert!(schedule.wakeup.is_some());
}

#[test]
fn the_store_keeps_each_lineages_schedule_until_it_is_empty() {
    let store = Store::in_memory();
    let lineage = Lineage(TerminalId::new());
    let mut schedule = Schedule::default();
    create(&mut schedule, "*/10 * * * *", true);
    // Saved as a version from before `kept` saved it, it is read as kept.
    store.save(lineage, &schedule).unwrap();
    let kept = Schedule {
        kept: true,
        ..schedule
    };
    assert_eq!(store.load().unwrap(), BTreeMap::from([(lineage, kept)]));
    store.remove(lineage).unwrap();
    assert!(store.load().unwrap().is_empty());
}

/// The service with live conversations: an actor whose fake provider records
/// what it is asked, in a host with its execution registry.
mod service {
    use super::*;
    use crate::{
        agent::Provider,
        agent_execution::HostedSession,
        chat::{
            Capabilities, Command, Event,
            protocol::{Adapter, ProcessSpec, Step},
            runtime::Update,
        },
        host::chat::{
            background_close::Journal,
            tests::{attached_command, completion_wake_host, completion_wake_record},
        },
        model::LaunchRecipe,
        terminal_ipc::{ChatCloseOutcome, ClientRequest, ServerResponse},
    };
    use serde_json::{Value, json};
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        time::Instant,
    };

    /// What the fake provider was asked, and how it answers.
    #[derive(Clone, Default)]
    struct Provided {
        commands: Arc<Mutex<Vec<Command>>>,
        refuses_runs: Arc<AtomicBool>,
        /// A run is taken without its turn starting yet.
        delays_turns: Arc<AtomicBool>,
        /// What the provider says at the next `Refresh` or `Interrupt`, rather
        /// than only that it is idle.
        says: Arc<Mutex<Option<Vec<Event>>>>,
        /// Done as the next run reaches the provider.
        on_run: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
        /// Done as the next `SetFastMode { enabled: false }` reaches the
        /// provider, used to pause the actor thread at deterministic points.
        on_pause: Arc<Mutex<std::collections::VecDeque<Box<dyn FnOnce() + Send>>>>,
    }

    impl Provided {
        fn runs(&self) -> Vec<String> {
            self.commands
                .lock()
                .unwrap()
                .iter()
                .filter_map(|command| match command {
                    Command::RunScheduled { prompt, .. } => Some(prompt.clone()),
                    _ => None,
                })
                .collect()
        }
    }

    /// A provider that takes a scheduled run as a turn, settles on
    /// `Refresh` or once interrupted, and exits on `RefreshPermissions`.
    struct Fake {
        provided: Provided,
        owned: bool,
    }

    impl Adapter for Fake {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![
                    Event::Capabilities(Capabilities {
                        stops_schedule: self.owned,
                        ..Capabilities::default()
                    }),
                    Event::Ready(true),
                ],
                ..Step::default()
            })
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            self.provided.commands.lock().unwrap().push(command.clone());
            if matches!(command, Command::RunScheduled { .. })
                && let Some(then) = self.provided.on_run.lock().unwrap().take()
            {
                then();
            }
            let events = match command {
                Command::RunScheduled { .. }
                    if self.provided.refuses_runs.load(Ordering::SeqCst) =>
                {
                    return Err("The provider refused the run".into());
                }
                Command::RunScheduled { .. }
                    if self.provided.delays_turns.load(Ordering::SeqCst) =>
                {
                    Vec::new()
                }
                Command::RunScheduled { .. } => vec![
                    Event::TurnStarted,
                    Event::Status {
                        busy: true,
                        detail: "Working".into(),
                    },
                ],
                Command::Prompt { .. } => vec![
                    Event::TurnStarted,
                    Event::Status {
                        busy: true,
                        detail: "Working".into(),
                    },
                ],
                Command::SetFastMode { enabled: true } => vec![
                    Event::TurnStarted,
                    Event::Status {
                        busy: true,
                        detail: "Working".into(),
                    },
                ],
                Command::SetFastMode { enabled: false } => {
                    if let Some(pause) = self.provided.on_pause.lock().unwrap().pop_front() {
                        pause();
                    }
                    Vec::new()
                }
                Command::Refresh | Command::Interrupt => {
                    let says = self.provided.says.lock().unwrap().take();
                    says.unwrap_or_else(|| {
                        vec![Event::Status {
                            busy: false,
                            detail: "Idle".into(),
                        }]
                    })
                }
                Command::RefreshPermissions => {
                    return Ok(Step {
                        writes: vec![json!({"exit": true})],
                        ..Step::default()
                    });
                }
                _ => Vec::new(),
            };
            Ok(Step {
                events,
                ..Step::default()
            })
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }

    fn until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    struct Fixture {
        directory: tempfile::TempDir,
        host: SharedHost,
        service: Handle,
    }

    struct Conversation {
        id: TerminalId,
        /// Its actor's execution instance, which its updates carry.
        instance: uuid::Uuid,
        handle: chat::runtime::Handle,
        provided: Provided,
        session: chat::Session,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let host = completion_wake_host();
            let registry =
                crate::host::model::Registry::at(&directory.path().join("registry.sqlite3"))
                    .unwrap();
            host.services()
                .set_execution_registry(Some(Arc::new(Mutex::new(registry))));
            let service = Handle::open(&host, &directory.path().join(FILE_NAME)).unwrap();
            host.services().set_schedules(Some(service.clone()));
            Self {
                directory,
                host,
                service,
            }
        }

        /// A live conversation whose provider exits once it reads a line;
        /// `owned` says whether cagents keeps its schedule. `notify`
        /// connects its actor to the host as the daemon's are.
        fn chat(&self, owned: bool, notify: bool) -> Conversation {
            let id = TerminalId::new();
            let instance = uuid::Uuid::new_v4();
            let recipe = LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: vec!["-c".into(), "read line".into()],
                working_directory: self.directory.path().into(),
                environment: BTreeMap::new(),
                unset_environment: Default::default(),
            };
            let spec = ProcessSpec::from(&recipe);
            let provided = Provided::default();
            let mut adapter = Fake {
                provided: provided.clone(),
                owned,
            };
            let mut initial = adapter.initialize().unwrap();
            let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
            let host = Arc::downgrade(&self.host);
            let handle = chat::runtime::Handle::start(
                spec,
                Box::new(adapter),
                initial,
                store,
                None,
                move |update: Update| {
                    if notify {
                        crate::host::chat::changed_owned(&host, id, instance, update);
                    }
                },
            )
            .unwrap();
            let launch = chat::Launch {
                provider: Provider::Claude,
                recipe,
                session_id: None,
                draft_model: None,
            };
            let session = completion_wake_record(&self.host, id, instance, handle.clone(), launch);
            until("the conversation never became ready", || handle.is_idle());
            Conversation {
                id,
                instance,
                handle,
                provided,
                session,
            }
        }

        fn authority(&self, chat: &Conversation) -> Authority {
            agent_execution::registry(&self.host)
                .unwrap()
                .lock()
                .unwrap()
                .register_agent_authority(&HostedSession::Chat(chat.session.clone()))
                .unwrap()
        }

        fn tick(&self) {
            self.service.tick(&self.host).unwrap();
        }

        fn schedule(&self, chat: &Conversation) -> Schedule {
            let lineage = lineage(&self.host, chat.id).unwrap();
            self.service
                .work()
                .schedules
                .get(&lineage)
                .cloned()
                .unwrap_or_default()
        }

        /// Adds a job in `chat` that is due now; recurring jobs use a cron
        /// whose next occurrence is safely beyond the test window.
        fn due_job(&self, chat: &Conversation, prompt: &str, recurring: bool) -> ScheduledJob {
            let lineage = lineage(&self.host, chat.id).unwrap();
            let now = chat::now_ms().unwrap();
            let cron = ["0 0 1 1 *", "0 0 1 7 *"]
                .into_iter()
                .find(|cron| next_after(cron, now).is_some_and(|next| next > now + MINUTE))
                .unwrap();
            let mut work = self.service.work();
            let mut schedule = work.schedules.get(&lineage).cloned().unwrap_or_default();
            let Outcome::Created(mut job) = apply(
                &mut schedule,
                Request::Create {
                    cron: cron.into(),
                    prompt: prompt.into(),
                    recurring,
                },
                now,
            )
            .unwrap() else {
                panic!("not created");
            };
            job.next_at = Some(now - 1);
            schedule.jobs.last_mut().unwrap().next_at = Some(now - 1);
            work.save(lineage, schedule);
            job
        }

        /// Reads the persisted schedule for `chat` directly from disk.
        fn persisted_schedule(&self, chat: &Conversation) -> Schedule {
            let lineage = lineage(&self.host, chat.id).unwrap();
            store::Store::open(&self.directory.path().join(FILE_NAME))
                .unwrap()
                .load()
                .unwrap()
                .remove(&lineage)
                .unwrap_or_default()
        }

        /// Sets a wakeup in `chat` that is due now.
        fn due_wakeup(&self, chat: &Conversation, prompt: &str) {
            self.wakeup_at(chat, prompt, chat::now_ms().unwrap() - 1);
        }

        /// Sets a wakeup in `chat` for `at`.
        fn wakeup_at(&self, chat: &Conversation, prompt: &str, at: u64) {
            let lineage = lineage(&self.host, chat.id).unwrap();
            let mut work = self.service.work();
            let mut schedule = work.schedules.get(&lineage).cloned().unwrap_or_default();
            schedule.wakeup = Some(Wakeup {
                at,
                reason: "r".into(),
                prompt: prompt.into(),
                missed: false,
            });
            work.save(lineage, schedule);
        }

        /// Makes `chat`'s provider exit.
        fn exit(&self, chat: &Conversation) {
            chat.handle
                .try_command(Command::RefreshPermissions)
                .unwrap();
            until("the provider never exited", || chat.handle.is_completed());
        }

        /// Notes that `chat`'s agent has been exited long enough that what
        /// comes due is missed.
        fn exited_long_ago(&self, chat: &Conversation) {
            let lineage = lineage(&self.host, chat.id).unwrap();
            self.service
                .work()
                .exited
                .insert(lineage, chat::now_ms().unwrap() - EXITED_MS);
        }

        fn live(&self, chat: &Conversation) -> Vec<Live> {
            let live = self.service.live(&self.host).unwrap();
            assert!(live.iter().any(|live| live.id == chat.id));
            live
        }
    }

    fn wakeup(prompt: &str) -> Request {
        Request::Wakeup {
            seconds: 60,
            reason: "r".into(),
            prompt: prompt.into(),
        }
    }

    fn create(prompt: &str) -> Request {
        Request::Create {
            cron: "*/10 * * * *".into(),
            prompt: prompt.into(),
            recurring: true,
        }
    }

    #[test]
    fn only_a_native_chat_cagents_keeps_the_schedule_of_schedules_through_it() {
        let fixture = Fixture::new();
        let owned = fixture.chat(true, false);
        let unowned = fixture.chat(false, false);

        let refused =
            |authority: &Authority| request(&fixture.host, authority, create("check")).unwrap_err();
        assert_eq!(refused(&Authority::default()), NOT_NATIVE);
        assert_eq!(refused(&fixture.authority(&unowned)), NOT_NATIVE);
        let stale = Authority::session(uuid::Uuid::new_v4().to_string());
        assert!(refused(&stale).contains("no longer registered"));
        assert!(fixture.schedule(&unowned).is_empty());

        let authority = fixture.authority(&owned);
        let Outcome::Created(job) = request(&fixture.host, &authority, create("check")).unwrap()
        else {
            panic!("not created")
        };
        assert_eq!(fixture.schedule(&owned).jobs, vec![job]);

        // Without the service, the agent hears why.
        {
            let state = fixture.host.lock().unwrap();
            state.services.set_schedules(None);
            state
                .services
                .set_schedules_failed(Some("disk full".into()));
        }
        let error = request(&fixture.host, &authority, Request::List).unwrap_err();
        assert!(
            error.contains("could not open its schedules (disk full)"),
            "{error}"
        );
        fixture.host.services().set_schedules_failed(None);
        let error = request(&fixture.host, &authority, Request::List).unwrap_err();
        assert!(error.contains("while cagents starts or stops"), "{error}");
    }

    #[test]
    fn the_readers_stop_is_kept_by_the_daemon_and_never_reaches_the_agent() {
        let fixture = Fixture::new();
        let owned = fixture.chat(true, false);
        let unowned = fixture.chat(false, false);
        let authority = fixture.authority(&owned);
        request(&fixture.host, &authority, create("check")).unwrap();
        request(&fixture.host, &authority, wakeup("look again")).unwrap();
        fixture.tick();
        assert_eq!(owned.handle.schedule_outline().jobs.len(), 1);

        let client = 7;
        let stop = |chat: &Conversation, stop| {
            attached_command(&fixture.host, client, chat.id, Command::StopScheduled(stop))
        };
        assert!(matches!(
            stop(&owned, Stop::Wakeup),
            Ok(ServerResponse::Accepted)
        ));
        assert!(fixture.schedule(&owned).wakeup.is_none());
        assert_eq!(fixture.schedule(&owned).jobs.len(), 1);
        assert!(matches!(
            stop(&owned, Stop::All),
            Ok(ServerResponse::Accepted)
        ));
        assert!(fixture.schedule(&owned).is_empty());
        fixture.tick();
        assert!(owned.handle.schedule_outline().is_empty());
        assert!(owned.provided.commands.lock().unwrap().is_empty());

        let error = stop(&unowned, Stop::All).unwrap_err();
        assert_eq!(error.message, chat::SCHEDULE_UNOWNED);
        assert!(unowned.provided.commands.lock().unwrap().is_empty());
        // Only the daemon shows and runs a schedule.
        for command in [
            Command::ShowSchedule(Schedule::default()),
            Command::RunScheduled {
                prompt: "p".into(),
                wakeup: false,
            },
        ] {
            assert!(attached_command(&fixture.host, client, owned.id, command).is_err());
        }
        assert!(owned.provided.commands.lock().unwrap().is_empty());
    }

    #[test]
    fn a_stop_mid_turn_holds_only_what_it_stopped_and_only_that_turn() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        let authority = fixture.authority(&chat);
        fixture.due_wakeup(&chat, "keep looping");
        fixture.tick();
        assert_eq!(chat.provided.runs(), ["keep looping"]);
        until("the run's turn never started", || !chat.handle.is_idle());
        let turn = chat.handle.turn_generation();

        // The loop sets its next wakeup; the reader stops it mid-turn.
        request(&fixture.host, &authority, wakeup("keep looping")).unwrap();
        stop(&fixture.host, chat.id, &Stop::All).unwrap();
        assert!(fixture.schedule(&chat).is_empty());
        let error = request(&fixture.host, &authority, wakeup("keep looping")).unwrap_err();
        assert_eq!(error, Held::STOPPED);
        // What the person asks for in the same turn is still scheduled.
        request(&fixture.host, &authority, create("something new")).unwrap();
        fixture.tick();
        assert!(fixture.service.work().held.contains_key(&Lineage(chat.id)));

        // The next turn may schedule again.
        chat.handle.try_command(Command::Refresh).unwrap();
        until("the turn never settled", || chat.handle.is_idle());
        fixture.due_wakeup(&chat, "next turn");
        fixture.tick();
        until("the next turn never started", || {
            chat.handle.turn_generation() > turn
        });
        fixture.tick();
        assert!(fixture.service.work().held.is_empty());
        request(&fixture.host, &authority, wakeup("keep looping")).unwrap();
    }

    #[test]
    fn a_due_run_waits_for_its_conversation_and_a_refusal_still_shows_the_schedule() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        fixture.due_wakeup(&chat, "first");
        fixture.tick();
        until("the run's turn never started", || !chat.handle.is_idle());

        // Due while busy: it waits.
        fixture.due_wakeup(&chat, "second");
        fixture.tick();
        assert_eq!(chat.provided.runs(), ["first"]);
        assert!(fixture.schedule(&chat).wakeup.is_some());
        chat.handle.try_command(Command::Refresh).unwrap();
        until("the turn never settled", || chat.handle.is_idle());

        // Refused while cagents takes no new work, and backed off...
        fixture.host.lock().unwrap().set_shutting_down(true);
        fixture.tick();
        fixture.host.lock().unwrap().set_shutting_down(false);
        assert_eq!(chat.provided.runs(), ["first"]);
        assert!(fixture.service.work().run_refused.contains_key(&chat.id));
        assert!(fixture.service.work().firing.is_empty());
        // ...yet what the reader stops meanwhile leaves the conversation.
        stop(&fixture.host, chat.id, &Stop::Wakeup).unwrap();
        fixture.tick();
        assert!(chat.handle.schedule_outline().is_empty());
        assert!(fixture.service.work().run_refused.contains_key(&chat.id));

        // Refused by the provider, likewise.
        fixture.service.work().run_refused.clear();
        chat.provided.refuses_runs.store(true, Ordering::SeqCst);
        fixture.due_wakeup(&chat, "third");
        fixture.tick();
        assert!(fixture.service.work().run_refused.contains_key(&chat.id));
        assert!(fixture.service.work().show_refused.is_empty());
        assert!(chat.handle.schedule_outline().wakeup.is_some());
    }

    /// A wakeup that came due long ago, as one does behind a long turn or
    /// while the agent was away, still runs, and says it is late. An agent
    /// that sets it again with the prompt it was run with sets what it asks.
    #[test]
    fn a_run_that_could_not_start_on_time_runs_late_and_says_so() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        let authority = fixture.authority(&chat);
        let due = chat::now_ms().unwrap() - chat::schedule::LAPSE_MS - 60 * MINUTE;
        fixture.wakeup_at(&chat, "/loop check CI", due);
        fixture.tick();
        until("the late run's turn never started", || {
            !chat.handle.is_idle()
        });
        let [run] = chat.provided.runs().try_into().unwrap();
        assert!(
            run.starts_with("/loop check CI\n\n(This scheduled run was due at "),
            "{run}"
        );
        assert!(run.contains(&chat::clock_label(due)), "{run}");
        assert!(fixture.schedule(&chat).wakeup.is_none());

        request(&fixture.host, &authority, wakeup(&run)).unwrap();
        let again = fixture.schedule(&chat).wakeup.unwrap();
        assert_eq!(again.prompt, "/loop check CI");
        // The conversation is shown it as cagents', which waits for it.
        fixture.tick();
        assert!(chat.handle.schedule_outline().kept);
    }

    /// A loop's wakeup is its only one: spent on a turn that can't reach the
    /// provider, it would end the loop.
    #[test]
    fn what_is_due_waits_while_the_network_is_lost() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        let look = |may_connect| fixture.service.look(&fixture.host, may_connect).unwrap();
        look(true);
        fixture.due_wakeup(&chat, "/loop check CI");
        assert_eq!(look(false), WAITING_RECHECK);
        assert!(chat.provided.runs().is_empty());
        assert!(fixture.service.work().firing.is_empty());
        assert!(!fixture.schedule(&chat).wakeup.unwrap().missed);

        look(true);
        until("the run's turn never started", || !chat.handle.is_idle());
        assert_eq!(chat.provided.runs(), ["/loop check CI"]);
        assert!(fixture.schedule(&chat).wakeup.is_none());
    }

    const LOST: &str = "API Error: Connection error.";

    fn error(message: &str) -> Event {
        Event::Error {
            message: message.into(),
            fatal: false,
        }
    }

    /// What ends a turn with `outcome`, before the error of one that failed,
    /// which Claude's adapter says last.
    fn ended(outcome: crate::notifications::Kind) -> Vec<Event> {
        vec![
            Event::TurnSettled,
            Event::TurnFinished { key: None, outcome },
            Event::Status {
                busy: false,
                detail: "Idle".into(),
            },
        ]
    }

    /// Runs the loop's wakeup, which is due.
    fn start_loop_turn(fixture: &Fixture, chat: &Conversation) {
        let before = chat.handle.turn_generation();
        fixture.tick();
        until("the loop's turn never started", || {
            chat.handle.turn_generation() > before && !chat.handle.is_idle()
        });
        fixture.tick();
        assert!(fixture.schedule(chat).wakeup.is_none());
    }

    /// Lets `chat`'s provider say `events`.
    fn say(chat: &Conversation, events: Vec<Event>) {
        *chat.provided.says.lock().unwrap() = Some(events);
        chat.handle.try_command(Command::Refresh).unwrap();
    }

    /// Ends the running turn, which fails with `failure` if there is one, and
    /// returns what is scheduled then.
    fn end_loop_turn(fixture: &Fixture, chat: &Conversation, failure: Option<&str>) -> Schedule {
        use crate::notifications::Kind;
        match failure {
            Some(failure) => {
                let mut events = ended(Kind::Failed);
                events.push(error(failure));
                say(chat, events);
                until("the turn never failed", || {
                    chat.handle.is_idle() && chat.handle.failure().as_deref() == Some(failure)
                });
            }
            None => {
                say(chat, ended(Kind::Succeeded));
                until("the turn never settled", || chat.handle.is_idle());
            }
        }
        fixture.tick();
        fixture.schedule(chat)
    }

    fn loop_turn(fixture: &Fixture, chat: &Conversation, failure: Option<&str>) -> Schedule {
        start_loop_turn(fixture, chat);
        end_loop_turn(fixture, chat, failure)
    }

    /// Lets the time come at which `chat`'s loop is tried again.
    fn retry_comes_due(fixture: &Fixture, chat: &Conversation) {
        let lineage = Lineage(chat.id);
        let due = chat::now_ms().unwrap() - 1;
        let mut work = fixture.service.work();
        let mut schedule = work.schedules[&lineage].clone();
        schedule.wakeup.as_mut().unwrap().at = due;
        work.loops.get_mut(&lineage).unwrap().again = Some(due);
        work.save(lineage, schedule);
    }

    /// The agent sets a loop's next wakeup in the turn the last one began, so
    /// a connection lost in that turn would end the loop.
    #[test]
    fn a_loop_whose_turn_lost_its_connection_is_tried_again() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        fixture.due_wakeup(&chat, "/loop check CI");
        for minutes in [1, 2, 4] {
            let now = chat::now_ms().unwrap();
            let again = loop_turn(&fixture, &chat, Some(LOST)).wakeup.unwrap();
            assert_eq!(again.prompt, "/loop check CI");
            let wait = again.at - now;
            assert!((minutes * MINUTE..(minutes + 1) * MINUTE).contains(&wait));
            // Once, and not before then.
            let runs = chat.provided.runs().len();
            fixture.tick();
            assert_eq!(chat.provided.runs().len(), runs);
            assert_eq!(fixture.schedule(&chat).wakeup, Some(again));
            retry_comes_due(&fixture, &chat);
        }
        // A job's turn in between, and a refused handover, don't make the next
        // pause a short one again.
        {
            let mut work = fixture.service.work();
            let work = &mut *work;
            let job = Due {
                chat: 0,
                lineage: Lineage(chat.id),
                item: Item::Job(uuid::Uuid::nil().to_string()),
                prompt: "check the mail".into(),
                at: 0,
            };
            work.loop_turn(&job, 0, None);
            assert_eq!(work.loops[&Lineage(chat.id)].failures, 3);
        }
        chat.provided.refuses_runs.store(true, Ordering::SeqCst);
        fixture.tick();
        chat.provided.refuses_runs.store(false, Ordering::SeqCst);
        fixture.service.work().run_refused.clear();
        let now = chat::now_ms().unwrap();
        let again = loop_turn(&fixture, &chat, Some(LOST)).wakeup.unwrap();
        assert!(again.at - now >= 8 * MINUTE);

        // Not for ever.
        retry_comes_due(&fixture, &chat);
        start_loop_turn(&fixture, &chat);
        fixture
            .service
            .work()
            .loops
            .get_mut(&Lineage(chat.id))
            .unwrap()
            .failures = 24;
        assert!(end_loop_turn(&fixture, &chat, Some(LOST)).is_empty());
        assert!(fixture.service.work().loops.is_empty());
    }

    /// A provider can say that it is idle before it says why the turn failed.
    #[test]
    fn a_loop_waits_for_the_error_of_its_failed_turn() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        fixture.due_wakeup(&chat, "/loop check CI");
        start_loop_turn(&fixture, &chat);
        say(&chat, ended(crate::notifications::Kind::Failed));
        until("the turn never settled", || chat.handle.is_idle());
        fixture.tick();
        assert!(fixture.schedule(&chat).is_empty());
        say(&chat, vec![error(LOST)]);
        until("the error never came", || chat.handle.failure().is_some());
        fixture.tick();
        assert!(fixture.schedule(&chat).wakeup.is_some());
    }

    #[test]
    fn a_loop_that_ended_or_failed_for_good_is_not_tried_again() {
        use crate::notifications::Kind;
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        fixture.due_wakeup(&chat, "/loop check CI");
        let failed = loop_turn(&fixture, &chat, Some("API Error: 400 invalid request"));
        assert!(failed.is_empty());

        // Its provider got over an error on the way, and then the turn ended
        // without a next one or was interrupted.
        for outcome in [Kind::Succeeded, Kind::Cancelled] {
            fixture.due_wakeup(&chat, "/loop check CI");
            start_loop_turn(&fixture, &chat);
            say(&chat, vec![error(LOST)]);
            until("the error never came", || chat.handle.failure().is_some());
            fixture.tick();
            assert!(fixture.schedule(&chat).is_empty());
            say(&chat, ended(outcome));
            until("the turn never settled", || chat.handle.is_idle());
            fixture.tick();
            assert!(fixture.schedule(&chat).is_empty());
            assert!(fixture.service.work().loops.is_empty());
        }

        // Stopped while it waits to be tried again.
        fixture.due_wakeup(&chat, "/loop check CI");
        assert!(loop_turn(&fixture, &chat, Some(LOST)).wakeup.is_some());
        stop(&fixture.host, chat.id, &Stop::Wakeup).unwrap();
        fixture.tick();
        assert!(fixture.schedule(&chat).is_empty());

        // The agent said in the turn that fails how the loop goes on.
        let authority = fixture.authority(&chat);
        fixture.due_wakeup(&chat, "/loop check CI");
        start_loop_turn(&fixture, &chat);
        request(&fixture.host, &authority, wakeup("/loop its own")).unwrap();
        let next = end_loop_turn(&fixture, &chat, Some(LOST)).wakeup.unwrap();
        assert_eq!(next.prompt, "/loop its own");

        // Stopped, by the reader or by the agent, in that turn.
        for by_agent in [false, true] {
            fixture.due_wakeup(&chat, "/loop check CI");
            start_loop_turn(&fixture, &chat);
            if by_agent {
                request(&fixture.host, &authority, Request::StopWakeup).unwrap();
            } else {
                stop(&fixture.host, chat.id, &Stop::All).unwrap();
            }
            assert!(end_loop_turn(&fixture, &chat, Some(LOST)).is_empty());
        }
    }

    /// After a restart the service can be there before the Wi-Fi is. A
    /// computer that never has a network may run its agents on a model of its
    /// own.
    #[test]
    fn what_is_due_runs_where_no_network_comes() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        fixture.due_wakeup(&chat, "/loop check CI");
        let next = fixture.service.look(&fixture.host, false).unwrap();
        assert_eq!(next, WAITING_RECHECK);
        assert!(chat.provided.runs().is_empty());

        fixture.service.work().network_by = Instant::now();
        fixture.service.look(&fixture.host, false).unwrap();
        until("the run's turn never started", || !chat.handle.is_idle());
        assert_eq!(chat.provided.runs(), ["/loop check CI"]);
    }

    /// While cagents restarts an agent, as the daemon does on an update, the
    /// conversation has no live session; what comes due meanwhile runs late
    /// once it is back, and says so.
    #[test]
    fn what_came_due_while_cagents_restarted_the_agent_runs_once_it_is_back() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        let due = chat::now_ms().unwrap() - 20 * MINUTE;
        fixture.wakeup_at(&chat, "check CI", due);
        let record = fixture.host.lock().unwrap().chats.remove(&chat.id).unwrap();
        // Nothing waits on a recheck meanwhile: its return wakes the service.
        let lineage = Lineage(chat.id);
        assert_eq!(fixture.service.tick(&fixture.host).unwrap(), IDLE_RECHECK);
        assert!(!fixture.service.work().exited.contains_key(&lineage));
        assert!(!fixture.schedule(&chat).missed());

        fixture.host.lock().unwrap().chats.insert(chat.id, record);
        fixture.tick();
        until("the late run's turn never started", || {
            !chat.handle.is_idle()
        });
        let [run] = chat.provided.runs().try_into().unwrap();
        assert_eq!(
            run,
            format!(
                "check CI\n\n(This scheduled run was due at {}, 20 minutes ago.)",
                chat::clock_label(due)
            )
        );
    }

    /// What comes due once the agent has exited waits for the reader, who
    /// may run or discard it; neither reaches the agent until it runs.
    #[test]
    fn what_came_due_after_the_agent_exited_waits_for_the_reader() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, true);
        fixture.exit(&chat);
        let lineage = Lineage(chat.id);

        // Just exited, it may be cagents restarting it: nothing is missed,
        // and the service looks again once that would be.
        fixture.due_wakeup(&chat, "look again");
        let next = fixture.service.tick(&fixture.host).unwrap();
        assert!(next <= Duration::from_millis(EXITED_MS), "{next:?}");
        assert!(next > WAITING_RECHECK, "{next:?}");
        assert!(fixture.service.work().exited.contains_key(&lineage));
        assert!(!fixture.schedule(&chat).missed());

        fixture.exited_long_ago(&chat);
        assert_eq!(fixture.service.tick(&fixture.host).unwrap(), IDLE_RECHECK);
        assert!(fixture.schedule(&chat).wakeup.unwrap().missed);
        let shown = chat.handle.schedule_outline();
        assert!(shown.paused && shown.wakeup.unwrap().missed);
        assert!(chat.provided.runs().is_empty());

        // Run now waits for the person to resume the agent.
        let client = 7;
        let error = attached_command(
            &fixture.host,
            client,
            chat.id,
            Command::RunMissed(Stop::Wakeup),
        )
        .unwrap_err();
        assert_eq!(error.message, EXITED);
        assert!(fixture.schedule(&chat).wakeup.unwrap().missed);
        // Discard drops it at once.
        assert!(matches!(
            attached_command(
                &fixture.host,
                client,
                chat.id,
                Command::StopScheduled(Stop::Wakeup)
            ),
            Ok(ServerResponse::Accepted)
        ));
        assert!(fixture.schedule(&chat).wakeup.is_none());
    }

    /// A missed run waits through the agent's return, and runs, late, once
    /// the reader asks.
    #[test]
    fn a_missed_run_runs_late_when_the_reader_asks() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        let due = chat::now_ms().unwrap() - 3 * 60 * MINUTE;
        fixture.wakeup_at(&chat, "/loop check CI", due);
        let lineage = Lineage(chat.id);
        {
            let mut work = fixture.service.work();
            let mut schedule = work.schedules[&lineage].clone();
            schedule.wakeup.as_mut().unwrap().missed = true;
            work.save(lineage, schedule);
        }
        assert_eq!(fixture.service.tick(&fixture.host).unwrap(), IDLE_RECHECK);
        assert!(chat.provided.runs().is_empty());
        assert!(chat.handle.schedule_outline().wakeup.unwrap().missed);

        // A pass that read the conversation while its agent had long been
        // exited, just before the person resumed it and pressed Run now.
        let mut stale = fixture.live(&chat);
        for live in &mut stale {
            live.running = false;
        }
        fixture.exited_long_ago(&chat);
        assert!(matches!(
            attached_command(&fixture.host, 7, chat.id, Command::RunMissed(Stop::Wakeup)),
            Ok(ServerResponse::Accepted)
        ));
        assert!(
            fixture
                .service
                .settle(&stale, chat::now_ms().unwrap())
                .is_empty()
        );
        assert!(!fixture.schedule(&chat).missed(), "Run now was undone");
        fixture.tick();
        until("the missed run's turn never started", || {
            !chat.handle.is_idle()
        });
        assert_eq!(
            chat.provided.runs(),
            [format!(
                "/loop check CI\n\n(This scheduled run was due at {}, 3 hours ago.)",
                chat::clock_label(due)
            )]
        );
        assert!(fixture.schedule(&chat).is_empty());
    }

    /// An agent cagents is starting is not exited, though its last provider
    /// is.
    #[test]
    fn an_agent_being_started_has_not_exited() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        fixture.due_wakeup(&chat, "look again");
        fixture.exit(&chat);
        fixture
            .host
            .lock()
            .unwrap()
            .chat_spawning
            .insert(chat.id, chat.session.clone());
        fixture.exited_long_ago(&chat);
        assert_eq!(fixture.service.tick(&fixture.host).unwrap(), IDLE_RECHECK);
        assert!(
            !fixture
                .service
                .work()
                .exited
                .contains_key(&Lineage(chat.id))
        );
        assert!(!fixture.schedule(&chat).missed());
    }

    /// An agent that can take a prompt again, as one back from exiting can,
    /// wakes the service to run what came due.
    #[test]
    fn a_conversation_that_can_take_a_prompt_wakes_the_service() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, true);
        let wakes = || fixture.service.0.wake.generation().unwrap();
        let before = wakes();
        crate::host::chat::changed_owned(
            &Arc::downgrade(&fixture.host),
            chat.id,
            chat.instance,
            Update::PromptAvailable,
        );
        assert!(wakes() > before);
    }

    #[test]
    fn a_stop_while_a_run_is_being_handed_over_stops_it() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        let authority = fixture.authority(&chat);
        let now = chat::now_ms().unwrap();

        // Stopped after it came due, before it was handed over.
        fixture.due_wakeup(&chat, "loop");
        let live = fixture.live(&chat);
        let due = fixture.service.settle(&live, now);
        assert_eq!(due.len(), 1);
        stop(&fixture.host, chat.id, &Stop::Wakeup).unwrap();
        let index = due[0].chat;
        assert!(matches!(
            fixture
                .service
                .fire(&fixture.host, &live[index], &due[0], now),
            Fired::Stopped
        ));
        assert!(chat.provided.runs().is_empty());
        assert!(fixture.service.work().firing.is_empty());

        // Stopped once handed over, before its turn started: that turn
        // may not set the loop going again.
        chat.provided.delays_turns.store(true, Ordering::SeqCst);
        fixture.due_wakeup(&chat, "loop");
        fixture.tick();
        assert_eq!(chat.provided.runs(), ["loop"]);
        let turn = chat.handle.turn_generation();
        assert_eq!(fixture.service.work().firing[&Lineage(chat.id)].turn, turn);
        request(&fixture.host, &authority, wakeup("loop")).unwrap();
        stop(&fixture.host, chat.id, &Stop::All).unwrap();
        let held = fixture.service.work().held[&Lineage(chat.id)].clone();
        assert!(held.refuses(
            &wakeup("loop"),
            chat::runtime::TurnState {
                generation: turn + 1,
                scheduled: Some(true),
                running: true,
                outcome: None,
            }
        ));
        assert!(!held.refuses(
            &wakeup("loop"),
            chat::runtime::TurnState {
                generation: turn + 1,
                scheduled: Some(false),
                running: true,
                outcome: None,
            }
        ));
        assert!(!held.refuses(
            &wakeup("loop"),
            chat::runtime::TurnState {
                generation: turn + 2,
                scheduled: Some(false),
                running: true,
                outcome: None,
            }
        ));
        // Once the delayed scheduled turn actually starts, it is refused.
        chat.handle
            .try_command(Command::SetFastMode { enabled: true })
            .unwrap();
        until("the delayed scheduled turn never started", || {
            chat.handle.turn_generation() == turn + 1
        });
        assert_eq!(chat.handle.turn_state().scheduled, Some(true));
        assert_eq!(
            request(&fixture.host, &authority, wakeup("loop")).unwrap_err(),
            Held::STOPPED
        );
        fixture.tick();
        assert_eq!(
            request(&fixture.host, &authority, wakeup("loop")).unwrap_err(),
            Held::STOPPED
        );
        // Once that turn finishes and the person starts the next turn, it may
        // schedule again.
        chat.handle.try_command(Command::Refresh).unwrap();
        until("the delayed scheduled turn never settled", || {
            chat.handle.takes_courier()
        });
        chat.handle
            .try_command(Command::Prompt {
                text: "person next turn".into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            })
            .unwrap();
        until("the person's next turn never started", || {
            chat.handle.turn_generation() == turn + 2
        });
        assert_eq!(chat.handle.turn_state().scheduled, Some(false));
        request(&fixture.host, &authority, wakeup("loop")).unwrap();
        fixture.tick();
        assert!(fixture.service.work().held.is_empty());

        // Stopped as it reached the provider, which then refused it: the
        // turn it held never comes, and the next may schedule again.
        chat.handle.try_command(Command::Refresh).unwrap();
        until("the conversation never settled", || {
            chat.handle.takes_courier()
        });
        chat.provided.delays_turns.store(false, Ordering::SeqCst);
        chat.provided.refuses_runs.store(true, Ordering::SeqCst);
        fixture.due_wakeup(&chat, "loop");
        let host = fixture.host.clone();
        let id = chat.id;
        *chat.provided.on_run.lock().unwrap() = Some(Box::new(move || {
            stop(&host, id, &Stop::All).unwrap();
        }));
        fixture.tick();
        assert_eq!(chat.provided.runs(), ["loop", "loop"]);
        assert!(fixture.service.work().run_refused.contains_key(&chat.id));
        assert!(fixture.service.work().firing.is_empty());
        assert!(fixture.schedule(&chat).is_empty());
        assert!(fixture.service.work().held.is_empty());
    }

    /// Regression test for #7738: a Stop pressed while a scheduled run is
    /// being handed over must never hold a turn the person starts ahead of
    /// that run, even if the person's turn asks to set a wakeup or recreate a
    /// stopped job.
    #[test]
    fn a_stop_during_handover_does_not_hold_the_persons_own_turn() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        let authority = fixture.authority(&chat);
        request(&fixture.host, &authority, create("check the build")).unwrap();
        fixture.due_wakeup(&chat, "keep looping");

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        chat.provided
            .on_pause
            .lock()
            .unwrap()
            .push_back(Box::new(move || {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            }));

        // Pause the actor while the conversation is still idle so we can
        // deterministically place the person's prompt ahead of the scheduled
        // run and press Stop during handover.
        let pause_handle = chat.handle.clone();
        let pause_thread = std::thread::spawn(move || {
            pause_handle
                .try_command(Command::SetFastMode { enabled: false })
                .unwrap();
        });
        entered_rx.recv().unwrap();

        let prompt_handle = chat.handle.clone();
        let prompt_thread = std::thread::spawn(move || {
            prompt_handle
                .try_command(Command::Prompt {
                    text: "set up the loop again".into(),
                    attachments: Vec::new(),
                    mode: chat::PromptMode::Send,
                })
                .unwrap();
        });
        until("the person's prompt never entered the actor queue", || {
            !chat.handle.local_command_queue_is_empty()
        });

        let tick_host = fixture.host.clone();
        let tick_service = fixture.service.clone();
        let tick_thread = std::thread::spawn(move || {
            tick_service.tick(&tick_host).unwrap();
        });
        until("the scheduled run never entered handover", || {
            fixture
                .service
                .work()
                .firing
                .contains_key(&Lineage(chat.id))
        });

        // 1. Stop is pressed while the run is being handed over (still idle).
        stop(&fixture.host, chat.id, &Stop::All).unwrap();
        assert!(fixture.schedule(&chat).is_empty());
        assert!(fixture.service.work().held.contains_key(&Lineage(chat.id)));

        // 2 & 3. Release the actor: the person's prompt starts turn 1 first,
        // and the scheduled run is refused because turn 1 is already running.
        release_tx.send(()).unwrap();
        pause_thread.join().unwrap();
        prompt_thread.join().unwrap();
        tick_thread.join().unwrap();

        assert!(chat.provided.runs().is_empty());
        assert_eq!(
            chat.handle.turn_state(),
            chat::runtime::TurnState {
                generation: 1,
                scheduled: Some(false),
                running: true,
                outcome: None,
            }
        );
        assert!(fixture.service.work().firing.is_empty());
        assert!(fixture.service.work().held.is_empty());

        // The person's own turn can freely set a wakeup and recreate a job
        // with the same prompt as the stopped job.
        request(&fixture.host, &authority, wakeup("keep looping")).unwrap();
        request(&fixture.host, &authority, create("check the build")).unwrap();
    }

    /// When a Stop during handover loses the race and the scheduled run DOES
    /// start its turn, that turn is still held and cannot reschedule what was
    /// stopped.
    #[test]
    fn a_stop_during_handover_still_holds_the_scheduled_run_when_it_starts() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        let authority = fixture.authority(&chat);
        request(&fixture.host, &authority, create("check the build")).unwrap();
        fixture.due_wakeup(&chat, "keep looping");

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        chat.provided
            .on_pause
            .lock()
            .unwrap()
            .push_back(Box::new(move || {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            }));

        let pause_handle = chat.handle.clone();
        let pause_thread = std::thread::spawn(move || {
            pause_handle
                .try_command(Command::SetFastMode { enabled: false })
                .unwrap();
        });
        entered_rx.recv().unwrap();

        let tick_host = fixture.host.clone();
        let tick_service = fixture.service.clone();
        let tick_thread = std::thread::spawn(move || {
            tick_service.tick(&tick_host).unwrap();
        });
        until("the scheduled run never entered handover", || {
            fixture
                .service
                .work()
                .firing
                .contains_key(&Lineage(chat.id))
        });

        stop(&fixture.host, chat.id, &Stop::All).unwrap();
        release_tx.send(()).unwrap();
        pause_thread.join().unwrap();
        tick_thread.join().unwrap();

        assert_eq!(chat.provided.runs(), ["keep looping"]);
        assert_eq!(
            chat.handle.turn_state(),
            chat::runtime::TurnState {
                generation: 1,
                scheduled: Some(true),
                running: true,
                outcome: None,
            }
        );
        assert!(fixture.service.work().firing.is_empty());
        assert_eq!(
            request(&fixture.host, &authority, wakeup("keep looping")).unwrap_err(),
            Held::STOPPED
        );
        assert_eq!(
            request(&fixture.host, &authority, create("check the build")).unwrap_err(),
            Held::STOPPED
        );
        // Something else the agent schedules still goes through.
        request(&fixture.host, &authority, create("something new")).unwrap();

        // Once the scheduled turn finishes, the person's next turn is not held.
        chat.handle.try_command(Command::Refresh).unwrap();
        until("the scheduled turn never settled", || {
            chat.handle.takes_courier()
        });
        chat.handle
            .try_command(Command::Prompt {
                text: "schedule it again".into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            })
            .unwrap();
        until("the person's turn never started", || {
            chat.handle.turn_generation() == 2
        });
        request(&fixture.host, &authority, wakeup("keep looping")).unwrap();
        request(&fixture.host, &authority, create("check the build")).unwrap();
    }

    /// If the person's turn was ALREADY running when Stop was pressed while a
    /// scheduled run was also in handover, refusing the scheduled run keeps
    /// the mid-turn hold on that running turn.
    #[test]
    fn a_refused_handover_keeps_a_mid_turn_stop_pressed_during_the_persons_turn() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        let authority = fixture.authority(&chat);
        fixture.due_wakeup(&chat, "keep looping");

        let (entered1_tx, entered1_rx) = std::sync::mpsc::channel();
        let (release1_tx, release1_rx) = std::sync::mpsc::channel();
        let (entered2_tx, entered2_rx) = std::sync::mpsc::channel();
        let (release2_tx, release2_rx) = std::sync::mpsc::channel();
        {
            let mut pauses = chat.provided.on_pause.lock().unwrap();
            pauses.push_back(Box::new(move || {
                entered1_tx.send(()).unwrap();
                release1_rx.recv().unwrap();
            }));
            pauses.push_back(Box::new(move || {
                entered2_tx.send(()).unwrap();
                release2_rx.recv().unwrap();
            }));
        }

        let pause1_handle = chat.handle.clone();
        let pause1_thread = std::thread::spawn(move || {
            pause1_handle
                .try_command(Command::SetFastMode { enabled: false })
                .unwrap();
        });
        entered1_rx.recv().unwrap();

        let prompt_handle = chat.handle.clone();
        let prompt_thread = std::thread::spawn(move || {
            prompt_handle
                .try_command(Command::Prompt {
                    text: "start a turn".into(),
                    attachments: Vec::new(),
                    mode: chat::PromptMode::Send,
                })
                .unwrap();
        });
        until("the person's prompt never entered the actor queue", || {
            !chat.handle.local_command_queue_is_empty()
        });

        let pause2_handle = chat.handle.clone();
        let pause2_thread = std::thread::spawn(move || {
            pause2_handle
                .try_command(Command::SetFastMode { enabled: false })
                .unwrap();
        });
        until("pause2 never entered the actor queue", || {
            chat.handle.local_command_queue_len() == 2
        });

        let tick_host = fixture.host.clone();
        let tick_service = fixture.service.clone();
        let tick_thread = std::thread::spawn(move || {
            tick_service.tick(&tick_host).unwrap();
        });
        until("the scheduled run never entered handover", || {
            fixture
                .service
                .work()
                .firing
                .contains_key(&Lineage(chat.id))
                && chat.handle.local_command_queue_len() == 3
        });

        release1_tx.send(()).unwrap();
        pause1_thread.join().unwrap();
        prompt_thread.join().unwrap();
        entered2_rx.recv().unwrap();

        // Turn 1 (person's) is now running while the scheduled run is still
        // queued behind pause2. Press Stop mid-turn.
        assert_eq!(
            chat.handle.turn_state(),
            chat::runtime::TurnState {
                generation: 1,
                scheduled: Some(false),
                running: true,
                outcome: None,
            }
        );
        stop(&fixture.host, chat.id, &Stop::All).unwrap();

        // Release pause2: RunScheduled is refused, yet the mid-turn hold on
        // turn 1 remains because Stop was pressed while turn 1 was running.
        release2_tx.send(()).unwrap();
        pause2_thread.join().unwrap();
        tick_thread.join().unwrap();

        assert!(chat.provided.runs().is_empty());
        assert_eq!(
            request(&fixture.host, &authority, wakeup("keep looping")).unwrap_err(),
            Held::STOPPED
        );

        // Turn 2 is not held.
        chat.handle.try_command(Command::Refresh).unwrap();
        until("turn 1 never settled", || chat.handle.takes_courier());
        chat.handle
            .try_command(Command::Prompt {
                text: "next turn".into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            })
            .unwrap();
        until("turn 2 never started", || {
            chat.handle.turn_generation() == 2
        });
        request(&fixture.host, &authority, wakeup("keep looping")).unwrap();
    }

    /// Even if the person's turn starts AND finishes while a stopped scheduled
    /// run is still in handover, the person's turn is never held (even before
    /// the run settles), and if the delayed scheduled run then starts turn 2,
    /// turn 2 IS held.
    #[test]
    fn a_delayed_stopped_run_after_the_persons_turn_still_holds_its_own_turn() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        let authority = fixture.authority(&chat);
        fixture.due_wakeup(&chat, "keep looping");

        let (entered1_tx, entered1_rx) = std::sync::mpsc::channel();
        let (release1_tx, release1_rx) = std::sync::mpsc::channel();
        let (entered2_tx, entered2_rx) = std::sync::mpsc::channel();
        let (release2_tx, release2_rx) = std::sync::mpsc::channel();
        {
            let mut pauses = chat.provided.on_pause.lock().unwrap();
            pauses.push_back(Box::new(move || {
                entered1_tx.send(()).unwrap();
                release1_rx.recv().unwrap();
            }));
            pauses.push_back(Box::new(move || {
                entered2_tx.send(()).unwrap();
                release2_rx.recv().unwrap();
            }));
        }

        let pause1_handle = chat.handle.clone();
        let pause1_thread = std::thread::spawn(move || {
            pause1_handle
                .try_command(Command::SetFastMode { enabled: false })
                .unwrap();
        });
        entered1_rx.recv().unwrap();

        let prompt_handle = chat.handle.clone();
        let prompt_thread = std::thread::spawn(move || {
            prompt_handle
                .try_command(Command::Prompt {
                    text: "quick turn".into(),
                    attachments: Vec::new(),
                    mode: chat::PromptMode::Send,
                })
                .unwrap();
        });
        until("prompt never queued", || {
            chat.handle.local_command_queue_len() == 1
        });

        let pause2_handle = chat.handle.clone();
        let pause2_thread = std::thread::spawn(move || {
            pause2_handle
                .try_command(Command::SetFastMode { enabled: false })
                .unwrap();
        });
        until("pause2 never queued", || {
            chat.handle.local_command_queue_len() == 2
        });

        let settle_handle = chat.handle.clone();
        let settle_thread = std::thread::spawn(move || {
            settle_handle.try_command(Command::Refresh).unwrap();
        });
        until("settle never queued", || {
            chat.handle.local_command_queue_len() == 3
        });

        let tick_host = fixture.host.clone();
        let tick_service = fixture.service.clone();
        let tick_thread = std::thread::spawn(move || {
            tick_service.tick(&tick_host).unwrap();
        });
        until("scheduled run never queued", || {
            fixture
                .service
                .work()
                .firing
                .contains_key(&Lineage(chat.id))
                && chat.handle.local_command_queue_len() == 4
        });

        // Stop while idle during handover.
        stop(&fixture.host, chat.id, &Stop::All).unwrap();

        // Release pause1: person's turn 1 starts and pauses before settling.
        release1_tx.send(()).unwrap();
        pause1_thread.join().unwrap();
        prompt_thread.join().unwrap();
        entered2_rx.recv().unwrap();

        // Even while the scheduled run is STILL in handover, the person's own
        // turn 1 is NOT held!
        assert_eq!(
            chat.handle.turn_state(),
            chat::runtime::TurnState {
                generation: 1,
                scheduled: Some(false),
                running: true,
                outcome: None,
            }
        );
        request(&fixture.host, &authority, wakeup("new person wakeup")).unwrap();

        // Release pause2: turn 1 settles, then the delayed scheduled run
        // starts turn 2 and IS held.
        release2_tx.send(()).unwrap();
        pause2_thread.join().unwrap();
        settle_thread.join().unwrap();
        tick_thread.join().unwrap();

        assert_eq!(chat.provided.runs(), ["keep looping"]);
        assert_eq!(
            chat.handle.turn_state(),
            chat::runtime::TurnState {
                generation: 2,
                scheduled: Some(true),
                running: true,
                outcome: None,
            }
        );
        assert_eq!(
            request(&fixture.host, &authority, wakeup("keep looping")).unwrap_err(),
            Held::STOPPED
        );
    }

    /// Same race as above, with `delays_turns = true`: when the delayed
    /// scheduled run is accepted after the person's turn 1 settled, `Fired::Ran`
    /// and `settle()` observe turn 1 (`scheduled: Some(false)`) before turn 2
    /// starts and must NOT prematurely drop the handover hold on turn 2.
    #[test]
    fn a_delayed_async_stopped_run_after_the_persons_turn_keeps_its_hold() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        let authority = fixture.authority(&chat);
        chat.provided.delays_turns.store(true, Ordering::SeqCst);
        fixture.due_wakeup(&chat, "keep looping");

        let (entered1_tx, entered1_rx) = std::sync::mpsc::channel();
        let (release1_tx, release1_rx) = std::sync::mpsc::channel();
        chat.provided
            .on_pause
            .lock()
            .unwrap()
            .push_back(Box::new(move || {
                entered1_tx.send(()).unwrap();
                release1_rx.recv().unwrap();
            }));

        let pause1_handle = chat.handle.clone();
        let pause1_thread = std::thread::spawn(move || {
            pause1_handle
                .try_command(Command::SetFastMode { enabled: false })
                .unwrap();
        });
        entered1_rx.recv().unwrap();

        let prompt_handle = chat.handle.clone();
        let prompt_thread = std::thread::spawn(move || {
            prompt_handle
                .try_command(Command::Prompt {
                    text: "quick turn".into(),
                    attachments: Vec::new(),
                    mode: chat::PromptMode::Send,
                })
                .unwrap();
        });
        until("prompt never queued", || {
            chat.handle.local_command_queue_len() == 1
        });

        let settle_handle = chat.handle.clone();
        let settle_thread = std::thread::spawn(move || {
            settle_handle.try_command(Command::Refresh).unwrap();
        });
        until("settle never queued", || {
            chat.handle.local_command_queue_len() == 2
        });

        let tick_host = fixture.host.clone();
        let tick_service = fixture.service.clone();
        let tick_thread = std::thread::spawn(move || {
            tick_service.tick(&tick_host).unwrap();
        });
        until("scheduled run never queued", || {
            fixture
                .service
                .work()
                .firing
                .contains_key(&Lineage(chat.id))
                && chat.handle.local_command_queue_len() == 3
        });

        stop(&fixture.host, chat.id, &Stop::All).unwrap();
        release1_tx.send(()).unwrap();
        pause1_thread.join().unwrap();
        prompt_thread.join().unwrap();
        settle_thread.join().unwrap();
        tick_thread.join().unwrap();

        // RunScheduled was accepted with delays_turns: generation is still 1
        // (the person's settled turn), so firing and the handover hold must
        // survive both Fired::Ran and a subsequent settle/tick!
        assert_eq!(chat.provided.runs(), ["keep looping"]);
        assert_eq!(
            chat.handle.turn_state(),
            chat::runtime::TurnState {
                generation: 1,
                scheduled: Some(false),
                running: true,
                outcome: None,
            }
        );
        fixture.tick();
        assert!(
            fixture
                .service
                .work()
                .firing
                .contains_key(&Lineage(chat.id))
        );
        assert!(fixture.service.work().held.contains_key(&Lineage(chat.id)));

        // Once the delayed scheduled turn 2 starts, it is refused BOTH before
        // and after tick/confirm_started runs.
        chat.handle
            .try_command(Command::SetFastMode { enabled: true })
            .unwrap();
        until("delayed scheduled turn 2 never started", || {
            chat.handle.turn_generation() == 2
        });
        assert_eq!(chat.handle.turn_state().scheduled, Some(true));
        assert_eq!(
            request(&fixture.host, &authority, wakeup("keep looping")).unwrap_err(),
            Held::STOPPED
        );
        fixture.tick();
        assert!(fixture.service.work().firing.is_empty());
        assert_eq!(
            request(&fixture.host, &authority, wakeup("keep looping")).unwrap_err(),
            Held::STOPPED
        );

        // Turn 3 (person's next turn) is not held.
        chat.handle.try_command(Command::Refresh).unwrap();
        until("turn 2 never settled", || chat.handle.takes_courier());
        chat.handle
            .try_command(Command::Prompt {
                text: "next turn".into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            })
            .unwrap();
        until("turn 3 never started", || {
            chat.handle.turn_generation() == 3
        });
        request(&fixture.host, &authority, wakeup("keep looping")).unwrap();
        fixture.tick();
        assert!(fixture.service.work().held.is_empty());
    }

    #[test]
    fn closing_a_conversation_drops_its_schedule() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        let authority = fixture.authority(&chat);
        request(&fixture.host, &authority, create("check")).unwrap();

        // Kept while a session of its lineage still runs.
        closed(&fixture.host, chat.id);
        fixture.tick();
        assert!(!fixture.schedule(&chat).is_empty());

        fixture.host.lock().unwrap().chats.remove(&chat.id);
        closed(&fixture.host, chat.id);
        fixture.tick();
        assert!(fixture.schedule(&chat).is_empty());
        let reopened = store::Store::open(&fixture.directory.path().join(FILE_NAME)).unwrap();
        assert!(reopened.load().unwrap().is_empty());
    }

    /// The person ends the chat from its pane. Its loop must not start a turn
    /// once they open the conversation again to read it.
    #[test]
    fn ending_a_chat_from_its_pane_drops_its_schedule() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        fixture.authority(&chat);
        fixture.due_wakeup(&chat, "keep looping");
        assert!(!fixture.schedule(&chat).is_empty());

        let gate = Arc::clone(&fixture.host.lock().unwrap().control_gate);
        let (journal, _retry) =
            Journal::start(fixture.directory.path().join("receipts"), Arc::clone(&gate));
        let receipt = uuid::Uuid::new_v4();
        journal
            .begin(
                &fixture.host,
                receipt,
                chat.session.clone(),
                gate.shared().retain(Arc::clone(&gate)),
                || false,
            )
            .unwrap();
        let outcome = loop {
            match journal.read(receipt).unwrap() {
                ChatCloseOutcome::Pending => {}
                outcome => break outcome,
            }
        };
        assert_eq!(outcome, ChatCloseOutcome::Finished(Ok(())));

        fixture.tick();
        assert!(fixture.schedule(&chat).is_empty());
        let reopened = store::Store::open(&fixture.directory.path().join(FILE_NAME)).unwrap();
        assert!(reopened.load().unwrap().is_empty());
    }

    /// The computer restarted, and the person deletes the channel that still
    /// shows the chat.
    #[test]
    fn closing_a_chat_that_no_longer_runs_drops_its_schedule() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        fixture.due_wakeup(&chat, "keep looping");
        fixture.exit(&chat);
        fixture.host.lock().unwrap().chats.remove(&chat.id);
        let mut session = chat.session.clone();
        session.native_continuity = chat::NativeContinuity::RetainedClaudeActor {
            protocol: chat::NativeContinuity::RETAINED_ACTOR_PROTOCOL,
        };
        session.proof.as_mut().unwrap().boot_id = crate::model::BootId::new("earlier-boot");

        crate::host::client::process_request(
            &fixture.host,
            1,
            ClientRequest::ChatCloseRetained { session },
        )
        .unwrap();
        fixture.tick();
        assert!(fixture.schedule(&chat).is_empty());
    }

    /// The computer restarted, and the person closes the terminal pane that
    /// still shows the agent's conversation.
    #[test]
    fn closing_a_lost_chat_from_its_terminal_pane_drops_its_schedule() {
        use crate::{
            agent_execution::{Destination, Origin, Spec, Submit, Surface, Target},
            close_proof::RetainedCloseRequest,
            device_service::Operation,
            model::{TerminalContinuity, TerminalExit, TerminalSession},
            workspace_model::{ModelEdit, removal::TerminalCleanupAuthority},
        };
        let fixture = Fixture::new();
        let root = fixture.directory.path().to_owned();
        let chat = fixture.chat(true, false);
        fixture.exit(&chat);
        let mut conversation = chat.session.clone();
        conversation.native_continuity = chat::NativeContinuity::RetainedClaudeActor {
            protocol: chat::NativeContinuity::RETAINED_ACTOR_PROTOCOL,
        };
        conversation.proof.as_mut().unwrap().boot_id = crate::model::BootId::new("earlier-boot");
        let registry = agent_execution::registry(&fixture.host).unwrap();
        fixture
            .host
            .services()
            .set_workspace_registry(Some(registry.clone()));
        {
            let mut registry = registry.lock().unwrap();
            registry
                .apply(&ModelEdit::OpenProject {
                    repository: root.clone(),
                    name: "Fixture".into(),
                    kind: crate::model::ProjectKind::Folder,
                })
                .unwrap();
            let request = Submit {
                name: None,
                destination: Destination::New(Spec {
                    provider: Provider::Claude,
                    account: None,
                    target: Target {
                        repository: root.clone(),
                        directory: root.clone(),
                        placement: None,
                    },
                    surface: Surface::Chat,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                }),
                prompt: "Fixture".into(),
                idempotency_key: "lost-chat".into(),
            };
            let agent = registry
                .submit_agent(&Origin::User, &request, 1)
                .unwrap()
                .agent;
            registry
                .bind_agent(agent.id, None, HostedSession::Chat(conversation.clone()))
                .unwrap();
        }
        fixture.due_wakeup(&chat, "keep looping");
        let source = TerminalSession {
            id: chat.id,
            launch: conversation.launch.recipe.clone(),
            owned_codex_listener: None,
            predecessor: None,
            recovery_origin: None,
            resume_hint: None,
            transcript_path: None,
            continuity: TerminalContinuity::Exited {
                last_exit: TerminalExit {
                    code: Some(0),
                    signal: None,
                    occurred_at_unix_ms: 1,
                },
            },
        };
        let basis = {
            let mut state = fixture.host.lock().unwrap();
            state.chats.remove(&chat.id);
            state.recovery_socket = Some(root.join("daemon.sock"));
            state.terminal_removal_basis(&source).unwrap()
        };

        crate::host::client::process_request(
            &fixture.host,
            1,
            ClientRequest::DeviceOperation {
                operation: Operation::CloseTerminalRetained(Box::new(RetainedCloseRequest {
                    source,
                    authority: TerminalCleanupAuthority::Local,
                    basis,
                    conversation: Box::new(conversation),
                })),
            },
        )
        .unwrap();
        fixture.tick();
        assert!(fixture.schedule(&chat).is_empty());
    }

    #[test]
    fn a_conversation_closed_to_be_resumed_keeps_its_schedule() {
        let close = |reopens: bool| {
            let fixture = Fixture::new();
            let chat = fixture.chat(true, false);
            let authority = fixture.authority(&chat);
            request(&fixture.host, &authority, create("check")).unwrap();
            let client = 17;
            attached_command(&fixture.host, client, chat.id, Command::Refresh).unwrap();
            if reopens {
                fixture.host.client_standing().reopens(client, chat.id);
            }
            crate::host::chat::process(
                &fixture.host,
                client,
                ClientRequest::ChatClose { chat_id: chat.id },
            )
            .unwrap();
            fixture.tick();
            fixture.schedule(&chat).jobs.len()
        };
        assert_eq!(close(true), 1, "the person can resume it after an update");
        assert_eq!(close(false), 0, "a reader closed it for good");
    }

    #[test]
    fn a_schedule_outlives_the_service_and_its_agent() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        let authority = fixture.authority(&chat);
        request(&fixture.host, &authority, create("check")).unwrap();
        request(&fixture.host, &authority, wakeup("look again")).unwrap();
        let kept = fixture.schedule(&chat);

        let reopened =
            Handle::open(&fixture.host, &fixture.directory.path().join(FILE_NAME)).unwrap();
        assert_eq!(
            reopened.work().schedules,
            BTreeMap::from([(Lineage(chat.id), kept.clone())])
        );

        // Its agent exits: the conversation shows what waits for it, paused,
        // and the reader can still stop it.
        chat.handle
            .try_command(Command::RefreshPermissions)
            .unwrap();
        until("the provider never exited", || chat.handle.is_completed());
        fixture.tick();
        let shown = chat.handle.schedule_outline();
        assert!(shown.paused);
        assert_eq!(shown.jobs.len(), 1);
        assert!(shown.wakeup.is_some());
        stop(&fixture.host, chat.id, &Stop::All).unwrap();
        fixture.tick();
        assert!(chat.handle.schedule_outline().is_empty());
        assert!(chat.provided.runs().is_empty());
    }

    #[test]
    fn schedules_that_cannot_be_opened_are_opened_later() {
        let fixture = Fixture::new();
        let path = fixture.directory.path().join("later.sqlite3");
        fixture.host.services().set_schedules(None);
        std::fs::create_dir(&path).unwrap();
        let scheduler = start_at(&fixture.host, &path).unwrap();
        let (service, error) = fixture.host.services().schedules_state();
        assert!(service.is_none() && error.is_some());

        std::fs::remove_dir(&path).unwrap();
        until("the schedules were never opened", || {
            scheduler.wake.notify();
            fixture.host.services().schedules().is_some()
        });
        until("the failure is still told", || {
            fixture.host.services().schedules_state().1.is_none()
        });
        drop(scheduler);
        assert!(fixture.host.services().schedules().is_none());
    }

    #[test]
    fn a_conversation_that_changes_wakes_the_service() {
        let fixture = Fixture::new();
        let path = fixture.directory.path().join("woken.sqlite3");
        fixture.host.services().set_schedules(None);
        let _scheduler = start_at(&fixture.host, &path).unwrap();
        let service = fixture.host.services().schedules().unwrap();
        // Its first look finds nothing, and it waits a minute to look again.
        std::thread::sleep(Duration::from_millis(200));
        let chat = fixture.chat(true, true);
        std::thread::sleep(Duration::from_millis(200));
        // Kept from before, unbeknown to the service's thread.
        let mut schedule = Schedule::default();
        apply(&mut schedule, create("check"), chat::now_ms().unwrap()).unwrap();
        service.work().save(Lineage(chat.id), schedule);
        assert!(chat.handle.schedule_outline().is_empty());

        chat.handle
            .try_command(Command::RunScheduled {
                prompt: "p".into(),
                wakeup: false,
            })
            .unwrap();
        until("the service never woke", || {
            chat.handle.schedule_outline().jobs.len() == 1
        });
    }

    #[test]
    fn a_crash_after_firing_a_scheduled_run_never_fires_it_twice() {
        let fixture = Fixture::new();
        let path = fixture.directory.path().join(FILE_NAME);
        let chat = fixture.chat(true, false);
        let lineage = Lineage(chat.id);
        let now = chat::now_ms().unwrap();

        // 1. One-shot job: already removed on disk before the provider runs it.
        let mut schedule = Schedule::default();
        let Outcome::Created(mut once) = apply(
            &mut schedule,
            Request::Create {
                cron: "* * * * *".into(),
                prompt: "run once".into(),
                recurring: false,
            },
            now,
        )
        .unwrap() else {
            panic!("expected created job");
        };
        once.next_at = Some(now - 1);
        schedule.jobs = vec![once];
        fixture.service.work().save(lineage, schedule);

        let disk_at_run = Arc::new(Mutex::new(None));
        let capture = Arc::clone(&disk_at_run);
        let store_path = path.clone();
        *chat.provided.on_run.lock().unwrap() = Some(Box::new(move || {
            let saved = Store::open(&store_path).unwrap().load().unwrap();
            *capture.lock().unwrap() = Some(saved.get(&lineage).cloned().unwrap_or_default());
        }));
        fixture.tick();
        assert_eq!(chat.provided.runs(), ["run once"]);
        let saved_mid_fire = disk_at_run
            .lock()
            .unwrap()
            .take()
            .expect("on_run must capture on-disk state");
        assert!(
            saved_mid_fire.jobs.is_empty(),
            "one-shot job must already be removed on disk when the provider receives it, or a SIGKILL here fires it twice: {saved_mid_fire:?}"
        );

        // Simulate restart right after provider went idle: a fresh Handle reading
        // what was on disk at `on_run` must not fire it a second time.
        chat.handle.try_command(Command::Refresh).unwrap();
        until("the conversation never settled", || {
            chat.handle.takes_courier()
        });
        let restarted = Handle::open(&fixture.host, &path).unwrap();
        restarted.tick(&fixture.host).unwrap();
        assert_eq!(chat.provided.runs(), ["run once"]);

        // 2. Wakeup: already cleared on disk before the provider runs it.
        fixture.due_wakeup(&chat, "wake once");
        let capture = Arc::clone(&disk_at_run);
        let store_path = path.clone();
        *chat.provided.on_run.lock().unwrap() = Some(Box::new(move || {
            let saved = Store::open(&store_path).unwrap().load().unwrap();
            *capture.lock().unwrap() = Some(saved.get(&lineage).cloned().unwrap_or_default());
        }));
        fixture.tick();
        assert_eq!(chat.provided.runs(), ["run once", "wake once"]);
        let saved_mid_fire = disk_at_run.lock().unwrap().take().unwrap();
        assert!(
            saved_mid_fire.wakeup.is_none(),
            "wakeup must already be cleared on disk when the provider receives it: {saved_mid_fire:?}"
        );

        chat.handle.try_command(Command::Refresh).unwrap();
        until("the conversation never settled", || {
            chat.handle.takes_courier()
        });

        // 3. Recurring job: already advanced past `now` on disk before firing.
        let now = chat::now_ms().unwrap();
        let mut schedule = Schedule::default();
        let Outcome::Created(mut recurring) = apply(
            &mut schedule,
            Request::Create {
                cron: "*/10 * * * *".into(),
                prompt: "repeat".into(),
                recurring: true,
            },
            now,
        )
        .unwrap() else {
            panic!("expected created job");
        };
        recurring.next_at = Some(now - 1);
        schedule.jobs = vec![recurring];
        fixture.service.work().save(lineage, schedule);

        let capture = Arc::clone(&disk_at_run);
        let store_path = path.clone();
        *chat.provided.on_run.lock().unwrap() = Some(Box::new(move || {
            let saved = Store::open(&store_path).unwrap().load().unwrap();
            *capture.lock().unwrap() = Some(saved.get(&lineage).cloned().unwrap_or_default());
        }));
        fixture.tick();
        let saved_mid_fire = disk_at_run.lock().unwrap().take().unwrap();
        assert_eq!(saved_mid_fire.jobs.len(), 1);
        assert!(
            saved_mid_fire.jobs[0].next_at.unwrap() > now,
            "recurring job must already be advanced on disk when the provider receives it: {saved_mid_fire:?}"
        );
    }

    #[test]
    fn a_refused_scheduled_run_restores_its_claimed_item_unless_stopped() {
        let fixture = Fixture::new();
        let path = fixture.directory.path().join(FILE_NAME);
        let chat = fixture.chat(true, false);
        let lineage = Lineage(chat.id);
        let now = chat::now_ms().unwrap();

        // One-shot job refused by provider is restored in memory and on disk.
        let mut schedule = Schedule::default();
        let Outcome::Created(mut once) = apply(
            &mut schedule,
            Request::Create {
                cron: "* * * * *".into(),
                prompt: "retry once".into(),
                recurring: false,
            },
            now,
        )
        .unwrap() else {
            panic!("expected created job");
        };
        once.next_at = Some(now - 1);
        schedule.jobs = vec![once.clone()];
        fixture.service.work().save(lineage, schedule);

        chat.provided.refuses_runs.store(true, Ordering::SeqCst);
        fixture.tick();
        assert_eq!(fixture.schedule(&chat).jobs, vec![once.clone()]);
        let saved = Store::open(&path).unwrap().load().unwrap();
        assert_eq!(saved[&lineage].jobs, vec![once.clone()]);

        // Recurring job refused by provider restores its due `next_at`.
        fixture.service.work().run_refused.clear();
        let mut schedule = Schedule::default();
        let Outcome::Created(mut recurring) = apply(
            &mut schedule,
            Request::Create {
                cron: "*/10 * * * *".into(),
                prompt: "retry repeat".into(),
                recurring: true,
            },
            now,
        )
        .unwrap() else {
            panic!("expected created job");
        };
        recurring.next_at = Some(now - 1);
        schedule.jobs = vec![recurring.clone()];
        fixture.service.work().save(lineage, schedule);
        fixture.tick();
        assert_eq!(fixture.schedule(&chat).jobs[0].next_at, Some(now - 1));
        let saved = Store::open(&path).unwrap().load().unwrap();
        assert_eq!(saved[&lineage].jobs[0].next_at, Some(now - 1));

        // If the user stops the one-shot job while it is being handed over and
        // the provider then refuses it, it stays stopped and is not restored.
        fixture.service.work().run_refused.clear();
        let schedule = Schedule {
            jobs: vec![once.clone()],
            ..Schedule::default()
        };
        fixture.service.work().save(lineage, schedule);
        let host = fixture.host.clone();
        let id = chat.id;
        let job_id = once.id.clone();
        *chat.provided.on_run.lock().unwrap() = Some(Box::new(move || {
            stop(&host, id, &Stop::Job(job_id)).unwrap();
        }));
        fixture.tick();
        assert!(fixture.schedule(&chat).jobs.is_empty());
        assert!(Store::open(&path).unwrap().load().unwrap().is_empty());
    }

    #[test]
    fn a_scheduled_run_does_not_fire_when_its_claim_cannot_be_saved() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        fixture.due_wakeup(&chat, "must commit first");

        fixture.service.work().store.break_for_test();
        fixture.tick();
        assert!(
            chat.provided.runs().is_empty(),
            "must not fire a scheduled run if advancing the schedule could not commit to disk"
        );
        assert!(fixture.schedule(&chat).wakeup.is_some());
        assert!(fixture.service.work().firing.is_empty());

        fixture.service.work().store.mend_for_test();
        fixture.service.work().run_refused.clear();
        fixture.tick();
        assert_eq!(chat.provided.runs(), ["must commit first"]);
        assert!(fixture.schedule(&chat).wakeup.is_none());
    }

    /// Deleting a one-time job while its handover is in flight reports
    /// deletion once, refuses a second delete, and prevents a subsequent
    /// provider refusal from resurrecting it. Once the handover is accepted
    /// (`Fired::Ran`)—before `TurnStarted`, during the scheduled turn, or in
    /// a later user turn before `work.firing` is pruned—deleting the consumed
    /// job reports that it is gone.
    #[test]
    fn a_delete_during_handover_of_a_one_time_job_succeeds_once_and_prevents_restoration() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        let authority = fixture.authority(&chat);
        let once = fixture.due_job(&chat, "delete once", false);
        let id = once.id.clone();

        chat.provided.refuses_runs.store(true, Ordering::SeqCst);
        let (tx, rx) = std::sync::mpsc::channel();
        let host = fixture.host.clone();
        let delete_authority = authority.clone();
        let delete_id = once.id;
        *chat.provided.on_run.lock().unwrap() = Some(Box::new(move || {
            let id = delete_id;
            let first = Request::Delete { id: id.clone() };
            let first = request(&host, &delete_authority, first);
            let second = request(&host, &delete_authority, Request::Delete { id });
            tx.send((first, second)).unwrap();
        }));
        fixture.tick();

        let (first, second) = rx.recv().unwrap();
        assert_eq!(first, Ok(Outcome::Deleted { id: id.clone() }));
        assert_eq!(second, Err(format!("No scheduled job with id '{id}'")));
        assert!(fixture.service.work().firing.is_empty());
        assert!(fixture.schedule(&chat).is_empty());
        assert!(fixture.persisted_schedule(&chat).is_empty());

        // Once `Fired::Ran` returns (even while `work.firing` still waits for
        // `Event::TurnStarted`), the job is no longer in handover.
        fixture.service.work().run_refused.clear();
        chat.provided.refuses_runs.store(false, Ordering::SeqCst);
        chat.provided.delays_turns.store(true, Ordering::SeqCst);
        let started = fixture.due_job(&chat, "started once", false);
        let id = started.id;
        fixture.tick();
        assert!(
            fixture
                .service
                .work()
                .firing
                .get(&Lineage(chat.id))
                .is_some_and(|firing| firing.accepted && !firing.stopped)
        );
        let delete = Request::Delete { id: id.clone() };
        assert_eq!(
            request(&fixture.host, &authority, delete),
            Err(format!("No scheduled job with id '{id}'"))
        );

        // Nor during the delayed scheduled turn itself.
        chat.handle
            .try_command(Command::SetFastMode { enabled: true })
            .unwrap();
        until("the delayed scheduled turn never started", || {
            chat.handle.turn_generation() == 1
        });
        assert_eq!(chat.handle.turn_state().scheduled, Some(true));
        let delete = Request::Delete { id: id.clone() };
        assert_eq!(
            request(&fixture.host, &authority, delete),
            Err(format!("No scheduled job with id '{id}'"))
        );

        // Nor if the scheduled turn completes and a user turn starts
        // (`scheduled == Some(false)`) before `settle()` clears `work.firing`.
        chat.handle.try_command(Command::Refresh).unwrap();
        until("the delayed scheduled turn never settled", || {
            chat.handle.takes_courier()
        });
        chat.handle
            .try_command(Command::Prompt {
                text: "person next turn".into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            })
            .unwrap();
        until("the person's next turn never started", || {
            chat.handle.turn_generation() == 2
        });
        assert_eq!(chat.handle.turn_state().scheduled, Some(false));
        assert!(
            fixture
                .service
                .work()
                .firing
                .get(&Lineage(chat.id))
                .is_some_and(|firing| firing.accepted && !firing.stopped)
        );
        let delete = Request::Delete { id: id.clone() };
        assert_eq!(
            request(&fixture.host, &authority, delete),
            Err(format!("No scheduled job with id '{id}'"))
        );
    }

    /// Stopping a wakeup while its handover is in flight reports
    /// `pending: true` once, `pending: false` on a second stop, and prevents
    /// a subsequent provider refusal from resurrecting it. Once the handover
    /// is accepted (`Fired::Ran`)—before `TurnStarted`, during the scheduled
    /// turn, or in a later user turn before `work.firing` is pruned—stopping
    /// reports `pending: false`.
    #[test]
    fn a_stop_wakeup_during_handover_reports_pending_once_and_prevents_restoration() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        let authority = fixture.authority(&chat);
        fixture.due_wakeup(&chat, "stop wakeup by agent");

        chat.provided.refuses_runs.store(true, Ordering::SeqCst);
        let (tx, rx) = std::sync::mpsc::channel();
        let host = fixture.host.clone();
        let stop_authority = authority.clone();
        *chat.provided.on_run.lock().unwrap() = Some(Box::new(move || {
            let first = request(&host, &stop_authority, Request::StopWakeup);
            let second = request(&host, &stop_authority, Request::StopWakeup);
            tx.send((first, second)).unwrap();
        }));
        fixture.tick();

        let (first, second) = rx.recv().unwrap();
        assert_eq!(first, Ok(Outcome::WakeupStopped { pending: true }));
        assert_eq!(second, Ok(Outcome::WakeupStopped { pending: false }));
        assert!(fixture.service.work().firing.is_empty());
        assert!(fixture.service.work().loops.is_empty());
        assert!(fixture.schedule(&chat).is_empty());
        assert!(fixture.persisted_schedule(&chat).is_empty());

        // If the delayed scheduled turn completes and a user turn starts
        // (`scheduled == Some(false)`) before `settle()` clears `work.firing`,
        // `firing.accepted` still keeps `StopWakeup` from reporting pending.
        fixture.service.work().run_refused.clear();
        chat.provided.refuses_runs.store(false, Ordering::SeqCst);
        chat.provided.delays_turns.store(true, Ordering::SeqCst);
        fixture.due_wakeup(&chat, "started wakeup");
        fixture.tick();
        assert!(
            fixture
                .service
                .work()
                .firing
                .get(&Lineage(chat.id))
                .is_some_and(|firing| firing.accepted && !firing.stopped)
        );
        chat.handle
            .try_command(Command::SetFastMode { enabled: true })
            .unwrap();
        until("the delayed scheduled turn never started", || {
            chat.handle.turn_generation() == 1
        });
        assert_eq!(chat.handle.turn_state().scheduled, Some(true));
        chat.handle.try_command(Command::Refresh).unwrap();
        until("the delayed scheduled turn never settled", || {
            chat.handle.takes_courier()
        });
        chat.handle
            .try_command(Command::Prompt {
                text: "person next turn".into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            })
            .unwrap();
        until("the person's next turn never started", || {
            chat.handle.turn_generation() == 2
        });
        assert_eq!(chat.handle.turn_state().scheduled, Some(false));
        assert!(
            fixture
                .service
                .work()
                .firing
                .get(&Lineage(chat.id))
                .is_some_and(|firing| firing.accepted && !firing.stopped)
        );
        assert_eq!(
            request(&fixture.host, &authority, Request::StopWakeup),
            Ok(Outcome::WakeupStopped { pending: false })
        );

        // Likewise immediately after `Fired::Ran`, before `Event::TurnStarted`
        // arrives (`turn.generation == firing.turn`).
        chat.handle.try_command(Command::Refresh).unwrap();
        until("the person's turn never settled", || {
            chat.handle.takes_courier()
        });
        fixture.due_wakeup(&chat, "accepted wakeup");
        fixture.tick();
        assert_eq!(chat.handle.turn_generation(), 2);
        assert!(
            fixture
                .service
                .work()
                .firing
                .get(&Lineage(chat.id))
                .is_some_and(|firing| firing.accepted && !firing.stopped)
        );
        assert_eq!(
            request(&fixture.host, &authority, Request::StopWakeup),
            Ok(Outcome::WakeupStopped { pending: false })
        );
    }

    /// Replacing a wakeup while the prior wakeup's handover is in flight
    /// marks the in-flight claim superseded and keeps the replacement wakeup
    /// in memory and on disk if the superseded run is refused. An invalid
    /// replacement leaves the in-flight claim intact so refusal restores it.
    #[test]
    fn a_wakeup_replacing_an_in_handover_wakeup_survives_refusal() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        let authority = fixture.authority(&chat);
        fixture.due_wakeup(&chat, "old wakeup");

        chat.provided.refuses_runs.store(true, Ordering::SeqCst);
        let (tx, rx) = std::sync::mpsc::channel();
        let host = fixture.host.clone();
        let service = fixture.service.clone();
        let replace_authority = authority.clone();
        let lineage = Lineage(chat.id);
        *chat.provided.on_run.lock().unwrap() = Some(Box::new(move || {
            request(&host, &replace_authority, wakeup("new wakeup")).unwrap();
            let stopped = service
                .work()
                .firing
                .get(&lineage)
                .is_some_and(|firing| firing.stopped);
            tx.send(stopped).unwrap();
        }));
        fixture.tick();

        assert!(rx.recv().unwrap());
        assert!(fixture.service.work().firing.is_empty());
        assert!(fixture.service.work().loops.is_empty());
        assert_eq!(
            fixture
                .schedule(&chat)
                .wakeup
                .as_ref()
                .map(|w| w.prompt.as_str()),
            Some("new wakeup")
        );
        assert_eq!(
            fixture
                .persisted_schedule(&chat)
                .wakeup
                .as_ref()
                .map(|w| w.prompt.as_str()),
            Some("new wakeup")
        );

        // A rejected replacement request does not mark the in-flight claim
        // stopped, so refusal still restores the original wakeup.
        stop(&fixture.host, chat.id, &Stop::All).unwrap();
        fixture.service.work().run_refused.clear();
        fixture.due_wakeup(&chat, "keep on invalid replace");
        let (err_tx, err_rx) = std::sync::mpsc::channel();
        let host = fixture.host.clone();
        *chat.provided.on_run.lock().unwrap() = Some(Box::new(move || {
            let err = request(&host, &authority, wakeup("   "));
            err_tx.send(err).unwrap();
        }));
        fixture.tick();

        assert!(err_rx.recv().unwrap().is_err());
        assert_eq!(
            fixture
                .schedule(&chat)
                .wakeup
                .as_ref()
                .map(|w| w.prompt.as_str()),
            Some("keep on invalid replace")
        );
        assert_eq!(
            fixture
                .persisted_schedule(&chat)
                .wakeup
                .as_ref()
                .map(|w| w.prompt.as_str()),
            Some("keep on invalid replace")
        );
    }

    /// Stopping a one-time job while its handover is in flight still holds
    /// the turn it starts from recreating the same job, even though the job
    /// was already removed from the schedule before handover.
    #[test]
    fn a_stop_during_handover_of_a_one_time_job_still_holds_its_turn() {
        let fixture = Fixture::new();
        let chat = fixture.chat(true, false);
        let authority = fixture.authority(&chat);
        let job = fixture.due_job(&chat, "check the build", false);

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        chat.provided
            .on_pause
            .lock()
            .unwrap()
            .push_back(Box::new(move || {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            }));

        let pause_handle = chat.handle.clone();
        let pause_thread = std::thread::spawn(move || {
            pause_handle
                .try_command(Command::SetFastMode { enabled: false })
                .unwrap();
        });
        entered_rx.recv().unwrap();

        let tick_host = fixture.host.clone();
        let tick_service = fixture.service.clone();
        let tick_thread = std::thread::spawn(move || {
            tick_service.tick(&tick_host).unwrap();
        });
        until("the one-time job never entered handover", || {
            fixture
                .service
                .work()
                .firing
                .contains_key(&Lineage(chat.id))
        });

        // The one-time job is already removed on disk and in `work.schedules`,
        // yet stopping it by ID still matches the in-flight handover and holds
        // the turn it starts.
        assert!(fixture.schedule(&chat).is_empty());
        assert!(fixture.persisted_schedule(&chat).is_empty());
        stop(&fixture.host, chat.id, &Stop::Job(job.id)).unwrap();
        release_tx.send(()).unwrap();
        pause_thread.join().unwrap();
        tick_thread.join().unwrap();

        assert_eq!(chat.provided.runs(), ["check the build"]);
        assert_eq!(
            request(&fixture.host, &authority, create("check the build")).unwrap_err(),
            Held::STOPPED
        );
        request(&fixture.host, &authority, create("something else")).unwrap();
    }
}

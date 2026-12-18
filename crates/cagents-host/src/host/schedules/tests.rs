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

    let held = Held::of(&Stop::Wakeup, &schedule, 3);
    assert!(held.refuses(&wakeup, 3) && !held.refuses(&create, 3));
    assert!(!held.refuses(&Request::List, 3) && !held.refuses(&Request::StopWakeup, 3));
    // The next turn, one the person starts after the Stop, may.
    assert!(!held.refuses(&wakeup, 4));

    let mut held = Held::of(&Stop::All, &schedule, 3);
    assert!(held.refuses(&wakeup, 2) && held.refuses(&create, 3));
    // Something the person asks for in that turn is still scheduled.
    assert!(!held.refuses(&other, 3));
    assert!(!held.refuses(&create, 4));

    let job = Held::of(&Stop::Job(job.id), &schedule, 7);
    assert!(!job.wakeup && job.refuses(&create, 7));
    held.add(job);
    assert_eq!(held.through, 7);
    assert_eq!(held.jobs, vec!["p".to_owned()]);
    assert_eq!(
        Held::of(&Stop::Job("x".into()), &schedule, 1),
        Held {
            through: 1,
            ..Held::default()
        }
    );
}

#[test]
fn a_schedule_that_cannot_be_saved_is_still_kept() {
    let mut work = Work {
        store: Store::in_memory(),
        schedules: BTreeMap::new(),
        shown: HashMap::new(),
        run_refused: HashMap::new(),
        show_refused: HashMap::new(),
        lineages: HashMap::new(),
        firing: HashMap::new(),
        held: HashMap::new(),
        exited: HashMap::new(),
    };
    work.store.break_for_test();
    let lineage = Lineage(TerminalId::new());
    let mut schedule = Schedule::default();
    create(&mut schedule, "* * * * *", true);
    work.save(lineage, schedule.clone());
    let kept = Schedule {
        kept: true,
        ..schedule
    };
    assert_eq!(work.schedules.get(&lineage), Some(&kept));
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
        host::chat::tests::{attached_command, completion_wake_host, completion_wake_record},
        model::LaunchRecipe,
        terminal_ipc::ServerResponse,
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
        /// Done as the next run reaches the provider.
        on_run: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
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
                Command::Refresh | Command::Interrupt => vec![Event::Status {
                    busy: false,
                    detail: "Idle".into(),
                }],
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
        assert_eq!(held.through, turn + 1);
        assert!(held.refuses(&wakeup("loop"), turn + 1));
        assert!(!held.refuses(&wakeup("loop"), turn + 2));

        // Stopped as it reached the provider, which then refused it: the
        // turn it held never comes, and the next may schedule again.
        fixture.service.work().held.clear();
        fixture.service.work().firing.clear();
        chat.handle.try_command(Command::Refresh).unwrap();
        until("the conversation never settled", || {
            chat.handle.takes_courier()
        });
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
        let held = fixture.service.work().held[&Lineage(chat.id)].clone();
        assert_eq!(held.through, chat.handle.turn_generation());
        assert!(!held.refuses(&wakeup("loop"), chat.handle.turn_generation() + 1));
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
}

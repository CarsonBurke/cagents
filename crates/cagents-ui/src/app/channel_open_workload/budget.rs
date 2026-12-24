//! What the window's own thread may execute for the things a person does in
//! a busy workspace: a budget a change can be held to on any machine.
//!
//! The whole application runs headless, with twenty chats at work and three of
//! them side by side, and is driven by the messages its event loop would
//! deliver. Each update and each frame is counted in the instructions the
//! thread retires, which other work on the machine does not change, unlike
//! wall time. Parsing and shaping, which the application hands to workers, run
//! between the counts. Presenting to a compositor is not part of it: `draw`
//! records into a headless renderer. Nor is what an update leaves for later,
//! such as saving a draft: those tasks are dropped.
//!
//! ```sh
//! mise run budget:ui
//! ```
//!
//! prints each scene and fails when one is over its budget. `BUDGETS` says what
//! to do then.
use super::measurements::{RetiredInstructions, answer_view_edits, settle_seeds};
use super::*;
use crate::agent::ActivityState;
use crate::chat;
use iced::runtime::user_interface::Cache;

/// Millions of instructions: a scene's whole cost, and its longest single
/// update or frame, during which the window answers nothing else.
struct Budget {
    scene: &'static str,
    whole: f64,
    longest: f64,
}

/// Set from a run on the build host, with [`TOLERANCE`] above for what differs
/// between runs. Raise one only in a change that says what the person gets for
/// it; lower it when a change makes its scene cheaper, so that the gain stays.
const BUDGETS: &[Budget] = &[];

/// How far over its budget a scene may run: hash seeds and allocation differ
/// between processes.
const TOLERANCE: f64 = 0.05;

/// Rounds each scene is measured, after two that warm it up.
const ROUNDS: usize = 9;

/// Exchanges in each chat's transcript, more than the window shows at once.
const TURNS: usize = 24;

const BUSY: usize = 20;
const SIDE_BY_SIDE: usize = 3;
const WINDOW: iced::Size = iced::Size::new(1600.0, 1000.0);

/// One round of a scene.
#[derive(Clone, Copy, Default)]
struct Cost {
    whole: u64,
    longest: u64,
}

/// A chat's connection, and the transcript its daemon holds.
struct Hosted {
    target: chat_ui::Target,
    handle: Arc<chat::client::ClientHandle>,
    body: Arc<chat::Snapshot>,
}

struct Window {
    app: Cagents,
    /// What answers the chats: a hidden chat's connection lets go of the
    /// transcript, and one that is shown asks for it again.
    hosted: Vec<Hosted>,
    renderer: cosmic::Renderer,
    cache: Option<Cache>,
    counter: RetiredInstructions,
    cost: Cost,
    executor: tokio::runtime::Runtime,
    pointer: iced::mouse::Cursor,
}

impl Window {
    /// Counts one uninterrupted stretch of the thread's work.
    fn hold<T>(&mut self, work: impl FnOnce(&mut Self) -> T) -> T {
        let before = self.counter.read();
        let done = work(self);
        let spent = self.counter.read() - before;
        self.cost.whole += spent;
        self.cost.longest = self.cost.longest.max(spent);
        done
    }

    fn update(&mut self, message: Message) {
        // A text layout's task is what shapes it, on a worker.
        let shapes = matches!(
            message,
            Message::ChatUi(chat_ui::Action::FlowRequest(..) | chat_ui::Action::FlowAvailable)
        );
        let task = self.hold(|window| window.app.update(message));
        if !shapes {
            return;
        }
        let Some(mut stream) = iced::runtime::task::into_stream(task) else {
            return;
        };
        let shaped = self.executor.block_on(async {
            use iced::futures::StreamExt as _;
            let mut shaped = Vec::new();
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Output(cosmic::Action::App(message)) = action {
                    shaped.push(message);
                }
            }
            shaped
        });
        for message in shaped {
            self.update(message);
        }
    }

    /// Handles `events`, then presents a frame as the shell does, and returns
    /// what the widgets asked for.
    fn frame(&mut self, events: &[iced::Event]) -> Vec<Message> {
        self.hold(|window| {
            let mut messages = Vec::new();
            let mut ui = iced::runtime::UserInterface::build(
                window.app.view(),
                WINDOW,
                window.cache.take().unwrap_or_default(),
                &mut window.renderer,
            );
            let redraw = iced::Event::Window(iced::window::Event::RedrawRequested(Instant::now()));
            for events in [events, std::slice::from_ref(&redraw)] {
                if !events.is_empty() {
                    drop(ui.update(
                        events,
                        window.pointer,
                        &mut window.renderer,
                        &mut iced::advanced::clipboard::Null,
                        &mut messages,
                    ));
                }
            }
            ui.draw(
                &mut window.renderer,
                &cosmic::theme::active(),
                &iced::advanced::renderer::Style::default(),
                window.pointer,
            );
            window.cache = Some(ui.into_cache());
            messages
        })
    }

    /// Sends each chat on screen the transcript its connection doesn't hold,
    /// as its daemon would, and returns the wakes that tell of it.
    fn hydrate(&self) -> Vec<Message> {
        self.hosted
            .iter()
            .filter(|chat| {
                chat_ui::shown_for_test(&self.app, chat.target.card)
                    && chat.handle.resident_snapshot_with_clock().is_none()
            })
            .map(|chat| {
                chat.handle
                    .publish_snapshot_for_test(chat::Snapshot::clone(&chat.body));
                Message::ChatUi(chat_ui::Action::Wake(
                    chat.target,
                    chat::client::Wake::Changed,
                ))
            })
            .collect()
    }

    /// Goes on as the event loop would until the window shows all it is going
    /// to: each round handles what arrived since the last frame, then draws.
    /// Returns how many messages the chats on screen had parsed for it.
    fn settle(&mut self) -> usize {
        let mut parsed = 0;
        for _ in 0..256 {
            let mut messages = self.frame(&[]);
            messages.retain(|message| {
                matches!(
                    message,
                    Message::ChatUi(
                        chat_ui::Action::FlowRequest(..) | chat_ui::Action::FlowAvailable
                    )
                )
            });
            messages.extend(self.hydrate());
            let ready = chat_ui::parse_for_test(&self.app);
            parsed += ready.len();
            messages.extend(ready);
            if messages.is_empty() {
                return parsed;
            }
            for message in messages {
                self.update(message);
            }
        }
        panic!("the window did not settle");
    }

    /// Handles `event` as the event loop does, the messages it causes
    /// included.
    fn event(&mut self, event: iced::Event) {
        for message in self.frame(&[event]) {
            self.update(message);
        }
        self.settle();
    }

    /// Opens a channel by its row, and returns how many messages were parsed
    /// before it showed everything.
    fn open(&mut self, channel_id: ChannelId) -> usize {
        self.update(Message::Sidebar(SidebarAction::OpenChannel { channel_id }));
        let mut parsed = self.settle();
        // The save the click defers comes due once the person has stayed.
        if self.app.navigation_save.is_some() {
            let due = self.app.navigation_save_generation;
            self.update(Message::NavigationSaveDue(due));
            parsed += self.settle();
        }
        parsed
    }

    fn scene(
        &mut self,
        name: &'static str,
        mut prepare: impl FnMut(&mut Self, usize),
        mut act: impl FnMut(&mut Self, usize),
    ) -> (&'static str, Cost) {
        let mut costs = Vec::with_capacity(ROUNDS);
        for round in 0..ROUNDS + 2 {
            prepare(self, round);
            self.cost = Cost::default();
            act(self, round);
            if round >= 2 {
                costs.push(self.cost);
            }
        }
        let median = |cost: fn(&Cost) -> u64| {
            let mut all = costs.iter().map(cost).collect::<Vec<_>>();
            all.sort_unstable();
            (all[all.len() / 2], all[0], all[all.len() - 1])
        };
        let (whole, whole_min, whole_max) = median(|cost| cost.whole);
        let (longest, _, longest_max) = median(|cost| cost.longest);
        let millions = |count: u64| count as f64 / 1e6;
        eprintln!(
            "{name:<44} whole {:>8.1} ({:.1} to {:.1})  longest {:>8.1} (to {:.1})",
            millions(whole),
            millions(whole_min),
            millions(whole_max),
            millions(longest),
            millions(longest_max),
        );
        (name, Cost { whole, longest })
    }
}

/// A chat whose provider goes on answering.
struct Answering {
    target: chat_ui::Target,
    handle: Arc<chat::client::ClientHandle>,
    generation: u64,
}

impl Answering {
    /// The next few words of the answer reach the connection.
    fn publish(&mut self) {
        self.generation += 1;
        let mut next = chat::Snapshot::clone(&self.handle.snapshot());
        next.generation = self.generation;
        let last = Arc::make_mut(next.items.last_mut().expect("a transcript"));
        let chat::ItemContent::Text { text, .. } = &mut last.content else {
            unreachable!("the transcript ends in an answer");
        };
        text.push_str(" and the next step reads the cache");
        self.handle.publish_delta_snapshot_for_test(next);
    }

    fn wake(&self, wake: chat::client::Wake) -> Message {
        Message::ChatUi(chat_ui::Action::Wake(self.target, wake))
    }
}

#[test]
#[ignore = "a budget; run optimized through `mise run budget:ui`"]
fn the_window_stays_within_its_budget() {
    let Some(counter) = RetiredInstructions::open() else {
        panic!("this machine has no instruction counter: run it on the build host");
    };
    crate::app::projection_oracle::disable();
    let scale = Scale {
        side_by_side: SIDE_BY_SIDE,
        ..Scale::LARGE
    };
    let (mut app, channels, _directory) = large_workspace(&scale);
    app.shared_views.skip_rediscovery_check();
    // The first hidden chat names no home, so it runs on the system account,
    // whose usage its reports carry.
    let reporting = app
        .durable
        .cards
        .iter()
        .filter(|card| card.existence.is_open() && matches!(card.kind, CardKind::Chat(_)))
        .nth(SIDE_BY_SIDE)
        .expect("a hidden chat")
        .id;
    if let Some(CardKind::Chat(session)) = app.card_state_mut(reporting).map(|card| &mut card.kind)
    {
        session
            .launch
            .recipe
            .environment
            .remove("CLAUDE_CONFIG_DIR");
    }
    settle_seeds(&mut app);
    answer_view_edits(&mut app);
    let open = app
        .durable
        .cards
        .iter()
        .filter(|card| card.existence.is_open())
        .filter_map(|card| match &card.kind {
            CardKind::Chat(session) => Some((card.id, card.generation, session.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    let mut chats = open
        .into_iter()
        .enumerate()
        .map(|(index, (card, generation, session))| {
            let target = chat_ui::Target { card, generation };
            let handle =
                chat_ui::open_long_chat_for_test(&mut app, target, session, TURNS, index < BUSY);
            Answering {
                target,
                generation: handle.snapshot().generation,
                handle,
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(chats.len(), scale.chats + SIDE_BY_SIDE - 1);
    let hosted = chats
        .iter()
        .map(|chat| Hosted {
            target: chat.target,
            handle: chat.handle.clone(),
            body: chat
                .handle
                .resident_snapshot_with_clock()
                .expect("a chat not shown yet has not let go of its transcript")
                .0,
        })
        .collect();
    let mut window = Window {
        app,
        hosted,
        renderer: crate::app::tests::headless_renderer(),
        cache: None,
        counter,
        cost: Cost::default(),
        executor: tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("an executor"),
        pointer: iced::mouse::Cursor::Unavailable,
    };
    // The window learns its size and what its first frame asks for.
    for message in window.frame(&[]) {
        window.update(message);
    }
    window.settle();
    let mut results = Vec::new();

    // The chat of each channel after the first, which holds several.
    let chat_of = |channel: usize| chats[SIDE_BY_SIDE - 1 + channel].target.card;
    // Each round opens a channel no round before it did.
    results.push(window.scene(
        "open a long chat for the first time",
        |_, _| {},
        |window, round| {
            let parsed = window.open(channels[1 + round]);
            assert!(chat_ui::shown_for_test(&window.app, chat_of(1 + round)));
            assert!(parsed > 0, "a chat opened for the first time is parsed");
        },
    ));
    results.push(window.scene(
        "switch between two long chats",
        |_, _| {},
        |window, round| {
            window.open(channels[1 + round % 2]);
            assert!(chat_ui::shown_for_test(&window.app, chat_of(1 + round % 2)));
        },
    ));

    // The channel with three chats side by side, all answering.
    window.open(channels[0]);
    let shown = chats
        .iter()
        .map(|chat| chat_ui::shown_for_test(&window.app, chat.target.card))
        .collect::<Vec<_>>();
    assert!(
        shown[..SIDE_BY_SIDE].iter().all(|shown| *shown) && !shown[SIDE_BY_SIDE..].contains(&true),
        "the first channel's chats, and no others, are on screen"
    );
    results.push(window.scene(
        "a frame in which nothing changed",
        |_, _| {},
        |window, _| drop(window.frame(&[])),
    ));
    let typed = chats[0].target;
    let key = |window: &mut Window| {
        let before = chat_ui::draft_for_test(&window.app, typed.card).len();
        window.update(Message::ChatUi(chat_ui::Action::Composer(
            typed,
            iced::widget::text_editor::Action::Edit(iced::widget::text_editor::Edit::Insert('a')),
        )));
        window.settle();
        let after = chat_ui::draft_for_test(&window.app, typed.card).len();
        assert_eq!(after, before + 1, "the key was typed");
    };
    results.push(window.scene(
        "type a key, nothing else at work",
        |_, _| {},
        |window, _| key(window),
    ));
    results.push(window.scene(
        "one of three visible chats says more",
        |_, _| {},
        |window, round| {
            let chat = &mut chats[round % SIDE_BY_SIDE];
            chat.publish();
            window.update(chat.wake(chat::client::Wake::Changed));
            window.settle();
        },
    ));
    results.push(window.scene(
        "a hidden chat says more",
        |_, _| {},
        |window, round| {
            let chat = &chats[SIDE_BY_SIDE + round % (BUSY - SIDE_BY_SIDE)];
            window.update(chat.wake(chat::client::Wake::Observed));
            window.settle();
        },
    ));
    results.push(window.scene(
        "a hidden chat stops or starts working",
        |_, _| {},
        |window, round| {
            let chat = &chats[SIDE_BY_SIDE];
            // The connection begins idle.
            let state = if round % 2 == 0 {
                ActivityState::Working
            } else {
                ActivityState::Idle
            };
            assert!(chat.handle.observe_activity_for_test(state));
            window.update(chat.wake(chat::client::Wake::Activity));
            window.settle();
        },
    ));
    results.push(window.scene(
        "type a key while twenty chats answer",
        |_, _| {},
        |window, _| {
            for (index, chat) in chats[..BUSY].iter_mut().enumerate() {
                let wake = if index < SIDE_BY_SIDE {
                    chat.publish();
                    chat::client::Wake::Changed
                } else {
                    chat::client::Wake::Observed
                };
                window.update(chat.wake(wake));
            }
            key(window);
        },
    ));

    let mut agent = crate::agent_execution::Agent::fixture_placed_in(channels[5]);
    agent.spec.target.repository = window.app.workspace_model.channels[5].repository.clone();
    results.push(window.scene(
        "an agent in another channel changes",
        |_, _| {},
        |window, round| {
            agent.name = Some(format!("worker {round}"));
            let model = &window.app.workspace_model;
            let edge = workspace_model_sync::ModelUpdate::Changed {
                sequence: model
                    .sequence
                    .max(window.app.shared_views.snapshot_sequence)
                    + 1,
                edit: crate::workspace_model::ModelEdit::AgentsChanged,
                changes: workspace_model_sync::EdgeChanges {
                    identity: Some(model.identity),
                    effects: crate::workspace_model::delta::EditEffects {
                        agents: vec![agent.clone()],
                        ..Default::default()
                    },
                    ..Default::default()
                },
            };
            window.update(Message::WorkspaceModelObserved(Box::new(edge)));
            window.settle();
            assert!(
                window.app.workspace_model.agents.contains(&agent),
                "the agent's change arrived"
            );
        },
    ));

    let moved = |window: &mut Window, position: iced::Point| {
        window.pointer = iced::mouse::Cursor::Available(position);
        window.event(iced::Event::Mouse(iced::mouse::Event::CursorMoved {
            position,
        }));
    };
    results.push(window.scene(
        "the pointer moves down a sidebar row",
        |_, _| {},
        |window, round| moved(window, iced::Point::new(120.0, 300.0 + 32.0 * round as f32)),
    ));
    results.push(window.scene(
        "the wheel turns a notch in a long chat",
        |window, _| moved(window, iced::Point::new(800.0, 400.0)),
        |window, round| {
            let y = if round % 2 == 0 { 120.0 } else { -120.0 };
            let delta = iced::mouse::ScrollDelta::Pixels { x: 0.0, y };
            let event = iced::Event::Mouse(iced::mouse::Event::WheelScrolled { delta });
            let places = |window: &Window| {
                chats[..SIDE_BY_SIDE]
                    .iter()
                    .map(|chat| chat_ui::reading_offset_for_test(&window.app, chat.target.card))
                    .collect::<Vec<_>>()
            };
            let before = places(window);
            window.event(event);
            assert_ne!(places(window), before, "the transcript scrolled");
        },
    ));

    let account = crate::account::Account::system(crate::agent::Provider::Claude).id();
    let now = chat::now_ms().expect("a clock");
    // Reports refine a reading the account already has.
    let probe = window.app.account_ui.begin_probe_for_test(
        &account,
        crate::account::schedule::Trigger::Tick,
        now,
    );
    window.update(Message::AccountUi(account_ui::Action::ProbeFinished(
        probe.answered(
            crate::account::probe::Outcome::Answered {
                identity: None,
                catalog: None,
                snapshot: Box::new(crate::account::UsageSnapshot::state(
                    crate::account::UsageStatus::Ok,
                    "",
                    now - 1,
                )),
            },
            false,
        ),
    )));
    window.settle();
    results.push(window.scene(
        "a hidden chat reports its account's usage",
        |_, _| {},
        |window, round| {
            let used = 0.01 * (round + 1) as f64;
            let report = crate::account::claude::parse_rate_limit_event(&serde_json::json!({
                "status": "allowed",
                "unifiedWindows": {"five_hour": {"utilization": used}},
            }))
            .expect("a report with a figure");
            let chat = &chats[SIDE_BY_SIDE];
            assert!(chat.handle.push_account_usage_for_test(
                crate::account::LiveReport::Claude(report),
                now + round as u64,
            ));
            window.update(chat.wake(chat::client::Wake::AccountUsage));
            window.settle();
            let shown = window
                .app
                .account_ui
                .snapshot_for_test(&account)
                .and_then(|snapshot| snapshot.windows.first())
                .map(|window| f64::from(window.used));
            assert!(
                shown.is_some_and(|shown| (shown - used).abs() < 1e-3),
                "the account shows the report"
            );
        },
    ));

    verdict(&results);
}

/// Fails with every scene over its budget, and says which could be lowered.
fn verdict(results: &[(&'static str, Cost)]) {
    let mut over = Vec::new();
    for (scene, cost) in results {
        let budget = BUDGETS
            .iter()
            .find(|budget| budget.scene == *scene)
            .unwrap_or_else(|| panic!("give {scene:?} a budget"));
        for (part, spent, allowed) in [
            ("whole", cost.whole, budget.whole),
            ("longest", cost.longest, budget.longest),
        ] {
            let spent = spent as f64 / 1e6;
            if spent > allowed * (1.0 + TOLERANCE) {
                over.push(format!(
                    "{scene}: {part} {spent:.1}, budget {allowed:.1} million instructions"
                ));
            } else if spent < allowed * (1.0 - 2.0 * TOLERANCE) {
                eprintln!(
                    "{scene}: {part} is down to {spent:.1} from {allowed:.1}; lower its budget"
                );
            }
        }
    }
    assert!(over.is_empty(), "over budget:\n{}", over.join("\n"));
}

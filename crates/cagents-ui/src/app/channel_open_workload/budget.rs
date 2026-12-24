//! What the window's own thread may execute for the things a person does in
//! a busy workspace: a budget a change can be held to on any machine.
//!
//! The whole application runs headless, with twenty chats at work and three of
//! them side by side, and is driven by the messages its event loop would
//! deliver. Each update and each frame is counted in the instructions the
//! thread retires, which other work on the machine does not change, unlike
//! wall time. Parsing and shaping, which the application hands to workers, run
//! between the counts. Presenting to a compositor is not part of it: `draw`
//! records into a headless renderer.
//!
//! ```sh
//! mise run budget:ui
//! ```
//!
//! prints each scene and fails when one is over its budget. `BUDGETS` says what
//! to do then.
use super::measurements::{RetiredInstructions, answer_view_edits, settle_seeds};
use super::*;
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

struct Window {
    app: Cagents,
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

    /// Goes on as the event loop would until the window shows all it is going
    /// to: each round handles what arrived since the last frame, then draws.
    fn settle(&mut self) {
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
            messages.extend(chat_ui::parse_for_test(&mut self.app));
            if messages.is_empty() {
                return;
            }
            for message in messages {
                self.update(message);
            }
        }
        panic!("the window did not settle");
    }

    fn open(&mut self, channel_id: ChannelId) {
        self.update(Message::Sidebar(SidebarAction::OpenChannel { channel_id }));
        self.settle();
        // The save the click defers comes due once the person has stayed.
        if self.app.navigation_save.is_some() {
            let due = self.app.navigation_save_generation;
            self.update(Message::NavigationSaveDue(due));
            self.settle();
        }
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
        .map(|(card, generation, session)| {
            let target = chat_ui::Target { card, generation };
            let handle = chat_ui::open_long_chat_for_test(&mut app, target, session, TURNS);
            Answering {
                target,
                generation: handle.snapshot().generation,
                handle,
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(chats.len(), scale.chats + SIDE_BY_SIDE - 1);
    let mut window = Window {
        app,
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
    let mut results = Vec::new();

    // Each round opens a channel no round before it did.
    results.push(window.scene(
        "open a long chat for the first time",
        |_, _| {},
        |window, round| window.open(channels[1 + round]),
    ));
    results.push(window.scene(
        "switch between two long chats",
        |_, _| {},
        |window, round| window.open(channels[1 + round % 2]),
    ));

    // The channel with three chats side by side, all answering.
    window.open(channels[0]);
    let shown = window
        .app
        .cards
        .iter()
        .filter(|(_, card)| chat_ui::shown_for_test(card))
        .count();
    assert_eq!(shown, SIDE_BY_SIDE, "three chats are on screen");
    results.push(window.scene(
        "a frame in which nothing changed",
        |_, _| {},
        |window, _| drop(window.frame(&[])),
    ));
    let typed = chats[0].target;
    let key = |window: &mut Window| {
        window.update(Message::ChatUi(chat_ui::Action::Composer(
            typed,
            iced::widget::text_editor::Action::Edit(iced::widget::text_editor::Edit::Insert('a')),
        )));
        window.settle();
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
        },
    ));

    let moved = |window: &mut Window, position: iced::Point| {
        window.pointer = iced::mouse::Cursor::Available(position);
        let event = iced::Event::Mouse(iced::mouse::Event::CursorMoved { position });
        drop(window.frame(&[event]));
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
            drop(window.frame(&[event]));
            window.settle();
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

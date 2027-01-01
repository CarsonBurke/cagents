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
//! whose tasks are dropped, unless a scene delivers it as the one that saves
//! a draft does.
//!
//! ```sh
//! mise run budget:ui
//! ```
//!
//! prints each scene and fails when one is over its budget. `BUDGETS` says what
//! to do then.
use super::measurements::{RetiredInstructions, answer_view_edits, settle_seeds};
use super::*;
use crate::agent::{ActivityState, Provider};
use crate::chat;
use crate::persistence::SavedConversation;
use cagents_conversation_history::{
    catalog::Found,
    scan::Summary,
    search::Keys,
    wire::{Heard, Messages, Passage},
};
use iced::runtime::{UserInterface, user_interface::Cache};

mod shown_again;

/// Millions of instructions: a scene's whole cost, and its longest single
/// update or frame, during which the window answers nothing else.
struct Budget {
    scene: &'static str,
    whole: f64,
    longest: f64,
}

impl Budget {
    const fn of(scene: &'static str, whole: f64, longest: f64) -> Self {
        Self {
            scene,
            whole,
            longest,
        }
    }
}

/// Set from a run on the build host, with [`TOLERANCE`] above for what differs
/// between runs. Raise one only in a change that says what the person gets for
/// it; lower it when a change makes its scene cheaper, so that the gain stays.
const BUDGETS: &[Budget] = &[
    Budget::of("open a long chat for the first time", 53.5, 14.5),
    Budget::of("switch between two long chats", 26.0, 14.2),
    Budget::of("a frame in which nothing changed", 3.8, 3.8),
    Budget::of("type a key, nothing else at work", 4.1, 3.8),
    Budget::of("save a message being written", 5.1, 3.8),
    Budget::of("one of three visible chats says more", 11.0, 4.6),
    Budget::of("a hidden chat says more", 4.1, 3.8),
    Budget::of("a hidden chat starts and stops working", 37.3, 14.9),
    Budget::of("type a key while twenty chats answer", 23.7, 6.9),
    Budget::of("an agent in another channel changes", 20.8, 16.9),
    Budget::of("the pointer moves down a sidebar row", 8.8, 4.9),
    Budget::of("scroll a long chat up and down again", 20.0, 5.5),
    Budget::of("type a letter in the sidebar's search", 17.5, 17.0),
    Budget::of("a chat starts and stops beside scheduled ones", 48.3, 15.6),
    Budget::of("open the resume picker on 2,000 chats", 117.0, 15.0),
    Budget::of("type a key in the resume picker", 20.0, 6.8),
    Budget::of("type a key in a new chat", 4.5, 4.2),
    Budget::of("a frame beside an open inspector", 2.5, 2.5),
    Budget::of("a hidden chat works beside an open inspector", 44.2, 13.7),
];

/// How far over its budget a scene may run: hash seeds and allocation differ
/// between processes.
const TOLERANCE: f64 = 0.05;

/// Rounds each scene is measured, after two that warm it up.
const ROUNDS: usize = 9;

/// Exchanges in each chat's transcript, more than the window shows at once.
const TURNS: usize = 24;

const BUSY: usize = 20;
const SIDE_BY_SIDE: usize = 3;
/// Chats outside every channel, each in a worktree of its own, that the last
/// scenes have.
const LOOSE: usize = 10;
/// Chats the resume picker lists: those cagents saved, then those found in
/// the providers' histories.
const SAVED: usize = 400;
const FOUND: usize = 1_600;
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

impl Hosted {
    fn changed(&self) -> Message {
        Message::ChatUi(chat_ui::Action::Wake(
            self.target,
            chat::client::Wake::Changed,
        ))
    }

    /// The daemon's transcript goes on, which the window isn't told.
    fn go_on(&mut self, more: &str) {
        let body = Arc::make_mut(&mut self.body);
        body.generation += 1;
        last_answer(body).push_str(more);
    }

    /// The daemon's page follows the conversation's end again, which publishes
    /// it anew.
    fn follow_end(&mut self) {
        if let Some((held, _)) = self.handle.resident_snapshot_with_clock()
            && held.generation > self.body.generation
        {
            self.body = held;
        }
        Arc::make_mut(&mut self.body).generation += 1;
        self.handle
            .deliver_snapshot_for_test(chat::Snapshot::clone(&self.body));
    }
}

fn last_answer(transcript: &mut chat::Snapshot) -> &mut String {
    let last = transcript.items.last_mut().expect("a transcript");
    match &mut Arc::make_mut(last).content {
        chat::ItemContent::Text { text, .. } => text,
        _ => unreachable!("the transcript ends in an answer"),
    }
}

/// The window as its shell lays it out, with the dialog open over it if there
/// is one.
fn laid_out<'a>(
    app: &'a Cagents,
    size: iced::Size,
    cache: Option<Cache>,
    renderer: &mut cosmic::Renderer,
) -> UserInterface<'a, cosmic::Action<Message>, cosmic::Theme, cosmic::Renderer> {
    UserInterface::build(
        cosmic::ApplicationExt::view_main(app),
        size,
        cache.unwrap_or_default(),
        renderer,
    )
}

struct Window {
    app: Cagents,
    size: iced::Size,
    /// What answers the chats: one that is shown asks what it missed while it
    /// was hidden, which is the whole transcript if its connection let go of it,
    /// and one that is scrolled asks for the page to be held or to follow.
    hosted: Vec<Hosted>,
    renderer: cosmic::Renderer,
    cache: Option<Cache>,
    /// Counts what the scenes cost, where that is wanted.
    counter: Option<RetiredInstructions>,
    cost: Cost,
    executor: tokio::runtime::Runtime,
    pointer: iced::mouse::Cursor,
    /// How far the window's clock is ahead.
    clock: Duration,
    _directory: tempfile::TempDir,
}

impl Window {
    /// Opens a window of `size` on a workspace of `scale` whose chats have
    /// `turns` exchanges each, the first `busy` of them at work. Returns the
    /// chats and the workspace's channels.
    fn on(
        scale: &Scale,
        size: iced::Size,
        turns: usize,
        busy: usize,
        counter: Option<RetiredInstructions>,
    ) -> (Self, Vec<Answering>, Vec<ChannelId>) {
        let (mut app, channels, directory) = large_workspace(scale);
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
        eprintln!(
            "{} of {} chats were still connecting; the scenes connect them all",
            open.iter()
                .filter(|(card, ..)| app.chat_start_pending(*card))
                .count(),
            open.len(),
        );
        let chats = open
            .into_iter()
            .enumerate()
            .map(|(index, (card, generation, session))| {
                let target = chat_ui::Target { card, generation };
                let handle = chat_ui::open_long_chat_for_test(
                    &mut app,
                    target,
                    session,
                    turns,
                    index < busy,
                );
                Answering { target, handle }
            })
            .collect::<Vec<_>>();
        assert_eq!(chats.len(), scale.chats + scale.side_by_side - 1);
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
        let mut window = Self {
            app,
            size,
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
            clock: Duration::ZERO,
            _directory: directory,
        };
        window.measure();
        (window, chats, channels)
    }

    /// Learns the window's size and what its first frame asks for.
    fn measure(&mut self) {
        for message in self.frame(&[]) {
            self.update(message);
        }
        self.settle();
    }

    /// Counts one uninterrupted stretch of the thread's work.
    fn hold<T>(&mut self, work: impl FnOnce(&mut Self) -> T) -> T {
        let count = |window: &Self| window.counter.as_ref().map_or(0, RetiredInstructions::read);
        let before = count(self);
        let done = work(self);
        let spent = count(self) - before;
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
            let mut ui = laid_out(
                &window.app,
                window.size,
                window.cache.take(),
                &mut window.renderer,
            );
            let now = Instant::now() + window.clock;
            let redraw = iced::Event::Window(iced::window::Event::RedrawRequested(now));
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
                .into_iter()
                .map(|message| match message {
                    cosmic::Action::App(message) => message,
                    _ => panic!("no scene uses what the shell itself draws"),
                })
                .collect()
        })
    }

    /// Where the window has the controls whose names start with `name`.
    fn places(&mut self, name: &str) -> Vec<iced::Rectangle> {
        self.parts()
            .into_iter()
            .filter(|(label, _)| label.starts_with(name))
            .map(|(_, place)| place)
            .collect()
    }

    /// The names of the window's controls and what its texts say, as a screen
    /// reader has them, with their places. Asking costs a scene nothing.
    fn parts(&mut self) -> Vec<(String, iced::Rectangle)> {
        let mut ui = laid_out(&self.app, self.size, self.cache.take(), &mut self.renderer);
        // Which is when a dialog is laid out.
        drop(ui.update(
            &[],
            self.pointer,
            &mut self.renderer,
            &mut iced::advanced::clipboard::Null,
            &mut Vec::new(),
        ));
        let nodes = ui.a11y_nodes(self.pointer);
        let parts = nodes
            .root()
            .iter()
            .chain(nodes.children())
            .map(|part| part.node())
            .filter_map(|part| {
                let name = part.label().or_else(|| part.value())?;
                Some((name.to_owned(), part.bounds()?))
            })
            .map(|(label, place)| {
                let place = iced::Rectangle::new(
                    iced::Point::new(place.x0 as f32, place.y0 as f32),
                    iced::Size::new((place.x1 - place.x0) as f32, (place.y1 - place.y0) as f32),
                );
                (label, place)
            })
            .collect();
        self.cache = Some(ui.into_cache());
        parts
    }

    /// Answers each chat on screen that asked its daemon what it missed: with
    /// the transcript if its connection let go of it or it went on, or else
    /// that nothing changed. Returns the wakes that tell of it.
    fn answer_shown(&self) -> Vec<Message> {
        self.hosted
            .iter()
            .filter(|chat| chat_ui::shown_for_test(&self.app, chat.target.card))
            .filter_map(|chat| {
                let held = chat.handle.resident_snapshot_with_clock();
                if held.is_none_or(|(held, _)| held.generation < chat.body.generation) {
                    chat.handle
                        .deliver_snapshot_for_test(chat::Snapshot::clone(&chat.body));
                } else if chat.handle.is_behind() {
                    chat.handle.deliver_unchanged_for_test();
                } else {
                    return None;
                }
                Some(chat.changed())
            })
            .collect()
    }

    /// Answers each chat that asked its daemon to hold the page it reads, as
    /// one does that is scrolled away from its end, or to follow the end again,
    /// which it shows nothing for until then. Returns what tells of it.
    fn answer_readers(&mut self) -> Vec<Message> {
        let mut answers = Vec::new();
        for chat in &mut self.hosted {
            let asked = chat_ui::page_command_for_test(&self.app, chat.target.card);
            let Some((command, follows)) = asked else {
                continue;
            };
            if follows {
                chat.follow_end();
                answers.push(chat.changed());
            }
            answers.push(Message::ChatUi(chat_ui::Action::CommandFinished(
                chat.target,
                command,
                Ok(()),
            )));
        }
        answers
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
                    Message::ResumeConversation(_)
                        | Message::ChatUi(
                            chat_ui::Action::FlowRequest(..) | chat_ui::Action::FlowAvailable
                        )
                )
            });
            messages.extend(self.answer_shown());
            messages.extend(self.answer_readers());
            let (told, ready) = chat_ui::parse_for_test(&self.app);
            parsed += ready;
            messages.extend(told);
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
        // Showing a chat has its connection wake it, whatever it holds.
        let shown = self
            .hosted
            .iter()
            .filter(|chat| chat_ui::shown_for_test(&self.app, chat.target.card))
            .map(Hosted::changed)
            .collect::<Vec<_>>();
        for wake in shown {
            self.update(wake);
        }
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
            "{name:<45} whole {:>8.1} ({:.1} to {:.1})  longest {:>8.1} (to {:.1})",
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
}

impl Answering {
    /// The next few words of the answer reach the connection.
    fn publish(&self) {
        let mut next = chat::Snapshot::clone(&self.handle.snapshot());
        next.generation += 1;
        last_answer(&mut next).push_str(" and the next step reads the cache");
        self.handle.publish_delta_snapshot_for_test(next);
    }

    fn wake(&self, wake: chat::client::Wake) -> Message {
        Message::ChatUi(chat_ui::Action::Wake(self.target, wake))
    }

    /// Fails where the window left out what the connection holds, which would
    /// make a scene cheap for doing nothing.
    fn assert_arrived(&self, window: &Window) {
        assert!(
            chat_ui::has_latest_answer_for_test(&window.app, self.target.card, &self.handle),
            "the window has the chat's latest answer: {}",
            chat_ui::opening_for_test(&window.app, self.target.card)
        );
    }

    /// The chat says more while it is hidden, which its connection doesn't tell
    /// the window again before the window has taken note.
    fn say_more_hidden(&self, window: &mut Window) {
        assert!(self.handle.observe_output_for_test());
        window.update(self.wake(chat::client::Wake::Observed));
        assert!(
            !self.handle.take_observed(),
            "the window took note that the chat said more"
        );
    }

    /// The chat takes a turn, from its start to its end. The connection begins
    /// idle.
    fn take_turn(&self, window: &mut Window) {
        for state in [ActivityState::Working, ActivityState::Idle] {
            assert!(self.handle.observe_activity_for_test(state));
            window.update(self.wake(chat::client::Wake::Activity));
            window.settle();
            assert_eq!(
                window
                    .app
                    .sidebar_state
                    .card_activity(self.target.card)
                    .map(|activity| activity.state),
                Some(state),
                "the sidebar knows what the chat does"
            );
        }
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
    let (mut window, mut chats, channels) = Window::on(&scale, WINDOW, TURNS, BUSY, Some(counter));
    let mut results = Vec::new();

    // The chat of each channel after the first, which holds several.
    let chat_of = |channel: usize| &chats[SIDE_BY_SIDE - 1 + channel];
    // Each round opens a channel no round before it did.
    results.push(window.scene(
        "open a long chat for the first time",
        |_, _| {},
        |window, round| {
            let parsed = window.open(channels[1 + round]);
            let chat = chat_of(1 + round);
            assert!(chat_ui::shown_for_test(&window.app, chat.target.card));
            chat.assert_arrived(window);
            assert!(
                parsed > 0,
                "a chat opened for the first time is parsed: {}",
                chat_ui::opening_for_test(&window.app, chat.target.card)
            );
        },
    ));
    results.push(window.scene(
        "switch between two long chats",
        |_, _| {},
        |window, round| {
            window.open(channels[1 + round % 2]);
            let chat = chat_of(1 + round % 2);
            assert!(chat_ui::shown_for_test(&window.app, chat.target.card));
            chat.assert_arrived(window);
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
    let key_in = |window: &mut Window, typed: chat_ui::Target| {
        let before = chat_ui::draft_for_test(&window.app, typed.card).len();
        window.update(Message::ChatUi(chat_ui::Action::Composer(
            typed,
            iced::widget::text_editor::Action::Edit(iced::widget::text_editor::Edit::Insert('a')),
        )));
        window.settle();
        let after = chat_ui::draft_for_test(&window.app, typed.card).len();
        assert_eq!(after, before + 1, "the key was typed");
    };
    let typed = chats[0].target;
    let key = |window: &mut Window| key_in(window, typed);
    results.push(window.scene(
        "type a key, nothing else at work",
        |_, _| {},
        |window, _| key(window),
    ));
    // The save the first key deferred comes due within a second.
    results.push(window.scene(
        "save a message being written",
        |window, _| key(window),
        |window, _| {
            assert_eq!(window.app.navigation_save, Some(DeferredSave::Snapshot));
            let due = window.app.navigation_save_generation;
            window.update(Message::NavigationSaveDue(due));
            window.settle();
            assert!(window.app.navigation_save.is_none(), "the save ran");
            assert_eq!(
                window.app.durable.chat_drafts.get(&typed.card),
                Some(&chat_ui::draft_for_test(&window.app, typed.card)),
                "the save holds what was typed"
            );
        },
    ));
    results.push(window.scene(
        "one of three visible chats says more",
        |_, _| {},
        |window, round| {
            let chat = &chats[round % SIDE_BY_SIDE];
            chat.publish();
            window.update(chat.wake(chat::client::Wake::Changed));
            window.settle();
            chat.assert_arrived(window);
        },
    ));
    results.push(window.scene(
        "a hidden chat says more",
        |_, _| {},
        |window, round| {
            chats[SIDE_BY_SIDE + round % (BUSY - SIDE_BY_SIDE)].say_more_hidden(window);
            window.settle();
        },
    ));
    results.push(window.scene(
        "a hidden chat starts and stops working",
        |_, _| {},
        |window, _| chats[SIDE_BY_SIDE].take_turn(window),
    ));
    results.push(window.scene(
        "type a key while twenty chats answer",
        |_, _| {},
        |window, _| {
            let (shown, hidden) = chats[..BUSY].split_at(SIDE_BY_SIDE);
            for chat in shown {
                chat.publish();
                window.update(chat.wake(chat::client::Wake::Changed));
            }
            for chat in hidden {
                chat.say_more_hidden(window);
            }
            key(window);
            for chat in &chats[..SIDE_BY_SIDE] {
                chat.assert_arrived(window);
            }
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
    let channel_rows = window.places("Open channel");
    results.push(window.scene(
        "the pointer moves down a sidebar row",
        |_, _| {},
        |window, round| moved(window, channel_rows[round].center()),
    ));
    results.push(window.scene(
        "scroll a long chat up and down again",
        |window, _| moved(window, iced::Point::new(800.0, 400.0)),
        |window, _| {
            let places = |window: &Window| {
                chats[..SIDE_BY_SIDE]
                    .iter()
                    .map(|chat| chat_ui::reading_offset_for_test(&window.app, chat.target.card))
                    .collect::<Vec<_>>()
            };
            for y in [120.0, -120.0] {
                let before = places(window);
                let delta = iced::mouse::ScrollDelta::Pixels { x: 0.0, y };
                window.event(iced::Event::Mouse(iced::mouse::Event::WheelScrolled {
                    delta,
                }));
                assert_ne!(places(window), before, "the transcript scrolled");
            }
        },
    ));

    // Either finds every worktree of the largest project.
    let find = |window: &mut Window, query: &str| {
        let query = query.to_owned();
        window.update(Message::Sidebar(SidebarAction::SearchChanged(query)));
        window.settle();
    };
    results.push(window.scene(
        "type a letter in the sidebar's search",
        |window, _| find(window, "w"),
        |window, _| find(window, "wt"),
    ));
    assert!(
        !window.places("Open worktree feature/wt-").is_empty(),
        "the search lists worktrees"
    );
    find(&mut window, "");

    // The provider of every resting chat, and of some no channel holds, will
    // run it again by itself, which the sidebar's rows say. After the scenes
    // above, so that they go without them.
    let project = &window.app.sidebar_model.projects[0];
    let (rows, paths): (Vec<_>, Vec<_>) = project.worktrees[1..=LOOSE]
        .iter()
        .map(|worktree| {
            let row = crate::sidebar::ChatRow::Worktree(project.id, worktree.id);
            (row, worktree.path.clone())
        })
        .unzip();
    for (index, path) in paths.into_iter().enumerate() {
        let state = super::card(
            format!("Watch CI {index}"),
            super::chat(&path, index),
            Existence::Open,
        );
        let CardKind::Chat(session) = state.kind.clone() else {
            unreachable!("the card holds a chat");
        };
        let target = chat_ui::Target {
            card: state.id,
            generation: state.generation,
        };
        let durable = Arc::make_mut(&mut window.app.durable);
        durable.cards.push(state);
        durable.card_scopes.insert(target.card, path);
        let handle =
            chat_ui::open_long_chat_for_test(&mut window.app, target, session, TURNS, false);
        chats.push(Answering { target, handle });
    }
    let schedule = chat::Schedule {
        wakeup: Some(chat::Wakeup {
            at: chat::now_ms().expect("a clock") + 30 * 60_000,
            ..Default::default()
        }),
        ..Default::default()
    };
    for chat in &chats[BUSY..] {
        chat.handle.observe_activity_for_test(ActivityState::Idle);
        window.update(chat.wake(chat::client::Wake::Activity));
        // Later than any generation the connection observed.
        assert!(
            chat.handle
                .observe_schedule_for_test(1 << 40, schedule.clone())
        );
        window.update(chat.wake(chat::client::Wake::Schedule));
    }
    window.settle();
    results.push(window.scene(
        "a chat starts and stops beside scheduled ones",
        |_, _| {},
        |window, _| {
            // One no scene before had start.
            chats[SIDE_BY_SIDE + 1].take_turn(window);
            assert!(
                rows.iter()
                    .all(|row| window.app.sidebar_state.row_schedule(*row).is_some()),
                "each worktree's row says its chat runs again"
            );
        },
    ));

    // Every chat the person ever had, by turns in the main checkout, one of
    // its worktrees, another project and no project at all.
    let projects = &window.app.sidebar_model.projects;
    let ran_in = |index: usize| -> PathBuf {
        match index % 4 {
            0 => projects[0].worktrees[0].path.clone(),
            1 => projects[0].worktrees[index].path.join("src"),
            2 => projects[1].worktrees[0].path.clone(),
            _ => format!("/home/user/notes/{index}").into(),
        }
    };
    let listed = (SAVED + FOUND) / 2;
    let saved = (0..SAVED)
        .map(|index| {
            let CardKind::Chat(session) = super::chat(&ran_in(index), index) else {
                unreachable!("the card holds a chat");
            };
            SavedConversation {
                card: CardId::new(),
                title: format!("Check the build {index}"),
                session,
                open: false,
                updated_at_unix_ms: index as i64,
            }
        })
        .collect::<Vec<_>>();
    let found = (SAVED..SAVED + FOUND)
        .map(|index| Found {
            seed: 0,
            path: format!("/home/user/.claude/projects/{index}.jsonl").into(),
            summary: Arc::new(Summary {
                id: uuid::Uuid::new_v4().to_string(),
                directory: ran_in(index),
                first_prompt: Some("Check the build and say what fails".into()),
                last_prompt: Some("Then fix what fails, one commit each".into()),
                last_reply: Some("Both failures are fixed, and the build passes.".into()),
                asked: "Then fix what fails, one commit each\n".repeat(12),
                ..Default::default()
            }),
            title: format!("Check the build {index}"),
            bytes: 1 << 20,
            titled: true,
            named: true,
            updated_at_unix_ms: index as i64,
        })
        .collect::<Vec<_>>();
    // As the picker's indexer thread builds search keys off the UI thread.
    let found_keys = found
        .iter()
        .map(|found| {
            Keys::without_place(
                &found.title,
                Provider::Claude,
                "",
                found.directory(),
                Some(&found.summary),
            )
        })
        .collect::<Vec<_>>();
    // Of the words searched for, an agent said "build" in each of them.
    let said = saved
        .iter()
        .filter_map(|chat| chat.session.launch.session_id.clone())
        .chain(found.iter().map(|chat| chat.summary.id.clone()))
        .map(|conversation| Heard {
            provider: Provider::Claude,
            conversation,
            words: 1,
            whole: false,
            together: false,
            passages: vec![Passage {
                by_reader: false,
                text: "Both failures are fixed, and the build passes.".into(),
            }],
        })
        .collect::<Vec<_>>();
    assert_eq!(said.len(), SAVED + FOUND);
    let picker = |window: &mut Window, action: resume_ui::Action| {
        window.update(Message::ResumeConversation(action));
        window.settle();
    };
    // As the picker's own thread tells it of what it reads.
    let told = |window: &mut Window, progress: resume_ui::Progress| {
        let progress = window.app.resume_progress_for_test(progress);
        picker(window, progress);
    };
    // The daemon looks through what was said once the person pauses.
    let hear = |window: &mut Window, heard: Vec<Heard>| {
        let answer = window.app.resume_answer_for_test(Messages {
            heard,
            read: SAVED + FOUND,
            total: SAVED + FOUND,
            ..Default::default()
        });
        picker(window, answer);
    };
    let search = |window: &mut Window, query: &str| {
        picker(window, resume_ui::Action::Query(query.to_owned()));
        hear(window, said.clone());
        window.app.resume_listed_for_test()
    };
    // From here on the person keeps to the keyboard.
    window.pointer = iced::mouse::Cursor::Unavailable;
    results.push(window.scene(
        "open the resume picker on 2,000 chats",
        |window, _| picker(window, resume_ui::Action::Close),
        |window, _| {
            use resume_ui::Progress;
            window.update(Message::ResumeConversation(resume_ui::Action::Open));
            // It would list the chats of whoever runs this.
            window.app.stop_reading_histories_for_test();
            window.settle();
            let seeds = vec![saved[0].session.clone()];
            told(window, Progress::saved(saved.clone(), seeds));
            told(window, Progress::Counted(FOUND));
            let (first, rest) = found.split_at(resume_ui::FIRST_BATCH);
            let (first_keys, rest_keys) = found_keys.split_at(resume_ui::FIRST_BATCH);
            let mut read = 0;
            for (batch, keys) in std::iter::once((first, first_keys)).chain(
                rest.chunks(resume_ui::BATCH)
                    .zip(rest_keys.chunks(resume_ui::BATCH)),
            ) {
                read += batch.len();
                told(
                    window,
                    Progress::Found {
                        conversations: batch.to_vec(),
                        keys: keys.to_vec(),
                        titles: Vec::new(),
                        matched: Vec::new(),
                        read,
                    },
                );
            }
            told(window, Progress::Finished);
            hear(window, Vec::new());
            assert_eq!(
                window.app.resume_listed_for_test(),
                listed,
                "the picker lists the chats of the project it was opened in"
            );
        },
    ));
    assert!(
        !window.places("Resume Check the build").is_empty(),
        "the picker is drawn over the window"
    );
    // The key leaves most of the chats, as one of the first letters does.
    results.push(window.scene(
        "type a key in the resume picker",
        |window, _| assert_eq!(search(window, "build "), listed),
        |window, _| {
            let fewer = search(window, "build 1");
            assert!(
                (listed / 2..listed).contains(&fewer),
                "one more key lists {fewer} of {listed} chats"
            );
        },
    ));
    picker(&mut window, resume_ui::Action::Close);

    // It opens beside the long chats, and slides into its place.
    let main = window.app.sidebar_model.projects[0].worktrees[0]
        .path
        .clone();
    let card = chat_ui::tests::draft_chat_in(&mut window.app, Provider::Claude, &main);
    let slid = window.app.workspace.tick(Duration::from_secs(1));
    drop(window.app.apply_viewport(slid, true, DurableChange::None));
    window.settle();
    assert!(!window.app.workspace.is_animating());
    assert!(chat_ui::shown_for_test(&window.app, card));
    let new_chat = chat_ui::target_for_test(&window.app, card);
    results.push(window.scene(
        "type a key in a new chat",
        |_, _| {},
        |window, _| key_in(window, new_chat),
    ));

    // An inspector asks what Projects lists where its pane works.
    window.open(channels[1]);
    let inspected = chats[SIDE_BY_SIDE].target.card;
    assert!(chat_ui::shown_for_test(&window.app, inspected));
    window.app.open_pane_inspector_now(inspected);
    window.settle();
    assert!(
        window.app.pane_inspector_layout(inspected).is_some(),
        "the chat's inspector is open beside it"
    );
    results.push(window.scene(
        "a frame beside an open inspector",
        |_, _| {},
        |window, _| drop(window.frame(&[])),
    ));
    let hidden = &chats[SIDE_BY_SIDE + 1];
    assert!(!chat_ui::shown_for_test(&window.app, hidden.target.card));
    results.push(window.scene(
        "a hidden chat works beside an open inspector",
        |_, _| {},
        |window, _| hidden.take_turn(window),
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

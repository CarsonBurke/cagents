//! This window and the program it goes to next.
//!
//! The window belongs to the version whose service runs on this computer. When
//! that becomes another one, the window goes to that version's program: its
//! host starts it beside this one, and this one works on until that is ready.
//! Then it finishes its saves, lets go of what only one program can hold and
//! stands still for as long as the next one needs to its first picture. If
//! that never comes, everything is taken back and goes on from there.
//!
//! The host is this program's own [`OwnHost`] or a keeper that outlives it,
//! which makes no difference here but at the very end.

use std::sync::{
    LazyLock, Mutex, PoisonError,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

use cagents::{
    instance::WATCH_WINDOW_MODE,
    pinned_process::PinnedProcess,
    terminal_ipc::any_version::Hello,
    window_words::{self, Facts, Heard, Listener, Program, Speaker, Word},
};

use super::*;
use crate::{
    take_over::{self, Hold, Succession, TakeoverReveal, Words},
    window_host::{self, OwnHost},
};
use follow::Following;
use leave::{Answer, How, Leaving, Left};

mod follow;
mod leave;

/// For what is in the way to be over, at first and at most.
const LOOK: Duration = Duration::from_secs(1);
const LOOK_LATER: Duration = Duration::from_secs(15);
/// Longer than a host lets a program prepare, for one that says nothing.
const LATE: Duration = Duration::from_secs(30);
/// After a key, for the next one.
const TYPES: Duration = Duration::from_secs(1);
/// For the program before to end, whose browser this one can't share.
const BEFORE_ENDS: Duration = Duration::from_secs(10);
/// How long a takeover window stays withheld while waiting for visible panes
/// to show their content before revealing anyway. Well under the host's 5 s
/// show deadline so a slow or unreachable provider never cancels takeover.
const TAKEOVER_CONTENT_WAIT: Duration = Duration::from_millis(1500);
/// How many times in a row a failed or slow save puts off a change for the
/// same run of the service before giving up on that run.
const MAX_SAVE_PUT_OFFS: u32 = 4;

/// What a program says of the window it leaves.
const WINDOW: &str = "window";
const PROCESS: &str = "process";

/// Whether the person presses, drags or composes something, in any window of
/// this process.
static HANDS: LazyLock<Arc<AtomicBool>> = LazyLock::new(Arc::default);
/// When the person last typed something there.
static TYPED: Mutex<Option<Instant>> = Mutex::new(None);
/// Whether the window stands still for another program, and has to hear of
/// everything the person does in it.
static STANDS_STILL: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Debug)]
pub enum Event {
    /// This service serves this computer now.
    Serves(Hello),
    /// Result of a direct check of the service after a protocol mismatch.
    CheckedService(u64, Option<Hello>),
    /// Looks again whether something is still in the way.
    Look(u64),
    /// No other window goes to its next program now.
    Turn(u64, Arc<follow::Turn>),
    Late(u64),
    /// Nothing once that end is gone. The instant is when the word arrived.
    Said(Speaks, Option<Word>, Instant),
    Left(Left),
    /// The person did something in the window while it stands still.
    Touched,
    /// The bounded wait for visible takeover panes to populate expired.
    RevealDeadline,
    /// This window presented its first frame and has been made visible.
    Presented,
    /// The program before has ended, or the wait for it timed out.
    Alone {
        before_exited: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speaks {
    Host,
    /// Whoever sees to the first moments of a program that took a window over.
    Watcher,
}

#[derive(Default)]
enum Stage {
    #[default]
    Settled,
    /// Another window has its turn.
    Queued,
    /// The next program prepares.
    Asked(Arc<follow::Turn>),
    /// The window is let go, or about to be.
    Leaving {
        _turn: Arc<follow::Turn>,
        /// Nothing once the host has said how it ends.
        answer: Option<mpsc::Sender<Answer>>,
        /// What happened since, for this program if it stays.
        since: Vec<Message>,
        /// Whether it stays because of something the person did since.
        withdrawn: bool,
    },
}

struct Host {
    speaker: Speaker,
    /// Nothing for a keeper.
    own: Option<OwnHost>,
}

pub(super) struct State {
    hold: Option<Arc<Hold>>,
    opening: Option<Opening>,
    me: Program,
    following: Following,
    stage: Stage,
    /// Tells an answer to an earlier stage from one to this.
    step: u64,
    /// How often in a row something was in the way.
    looks: u32,
    /// How often in a row a failed or slow save put off this service run.
    save_put_offs: u32,
    /// The program asked for last, which stays known when another service
    /// makes it the wrong one.
    next: Option<PathBuf>,
    /// What the host calls it.
    ask: u64,
    /// The service run of `ask`, kept across a local put-off so a late
    /// `Word::Stay(_, Some(crashed))` for that attempt still records the crash.
    asked_run: Option<u32>,
    /// How it crashed, in one clause.
    crashed: Option<String>,
    /// How the program crashed that this one was started after, until a
    /// service is there to hear of it.
    after_crash: Option<String>,
    host: Option<Host>,
    watcher: Option<Speaker>,
    /// The program before, while it lives.
    before: Option<u32>,
    /// Whether the program before was in focused native macOS full screen, so
    /// this window should enter full screen once it has presented its first
    /// frame (and is visible) and `before` has exited.
    enter_fullscreen_after_takeover: bool,
    /// Whether this takeover window opened in the background on macOS and
    /// should activate once its first frame presents because the previous
    /// window was focused.
    activate_on_macos_after_takeover: bool,
    /// Deferred reveal of a takeover window held until visible panes have
    /// content or [`TAKEOVER_CONTENT_WAIT`] expires.
    pending_reveal: Option<TakeoverReveal>,
    /// Whether this window has presented its first frame and been made visible.
    window_presented: bool,
    /// Whether the previous process has exited.
    before_exited: bool,
    closes: bool,
    /// A direct service check in flight after a protocol mismatch, before
    /// deciding whether this window will change by itself.
    checking_service: Option<u64>,
    service_check: u64,
    #[cfg(test)]
    reported_crashes: Vec<(PathBuf, String)>,
    say: async_channel::Sender<Event>,
    said: async_channel::Receiver<Event>,
}

impl Default for State {
    fn default() -> Self {
        let (say, said) = async_channel::unbounded();
        Self {
            hold: None,
            opening: None,
            me: Program::default(),
            following: Following::default(),
            stage: Stage::default(),
            step: 0,
            looks: 0,
            save_put_offs: 0,
            next: None,
            ask: 0,
            asked_run: None,
            crashed: None,
            after_crash: None,
            host: None,
            watcher: None,
            before: None,
            enter_fullscreen_after_takeover: false,
            activate_on_macos_after_takeover: false,
            pending_reveal: None,
            window_presented: false,
            before_exited: false,
            closes: false,
            checking_service: None,
            service_check: 0,
            #[cfg(test)]
            reported_crashes: Vec::new(),
            say,
            said,
        }
    }
}

impl State {
    pub(super) fn new(with: Option<Succession>) -> Self {
        let mut state = Self::default();
        let Some(with) = with else {
            return state;
        };
        state.before = with
            .facts
            .get(PROCESS)
            .and_then(|process| u32::try_from(process.as_u64()?).ok());
        state.enter_fullscreen_after_takeover = should_enter_fullscreen_after_takeover(
            cfg!(target_os = "macos"),
            &with.facts,
            state.before.is_some(),
        );
        state.activate_on_macos_after_takeover = with
            .reveal
            .as_ref()
            .is_some_and(|reveal| reveal.activate_on_macos);
        state.pending_reveal = with.reveal;
        state.hold = Some(with.hold);
        state.opening = with.opening;
        state.me = with.me;
        state.following = Following::new(take_over::own_tree(), with.tried);
        state.after_crash = with.after_crash;
        if let Some(Words {
            speaker,
            listener,
            keeper,
        }) = with.words
        {
            let speaks = if keeper {
                state.host = Some(Host { speaker, own: None });
                Speaks::Host
            } else {
                state.watcher = Some(speaker);
                Speaks::Watcher
            };
            state.listen(listener, speaks);
        }
        state
    }

    fn listen(&self, mut listener: Listener, speaks: Speaks) {
        let say = self.say.clone();
        let listens = std::thread::Builder::new()
            .name("window-hears".into())
            .spawn(move || {
                loop {
                    let word = match listener.hear(None) {
                        Heard::Word(word, _) => Some(word),
                        Heard::Nothing => continue,
                        Heard::End => None,
                    };
                    let heard = Instant::now();
                    let last = word.is_none();
                    if say.send_blocking(Event::Said(speaks, word, heard)).is_err() || last {
                        return;
                    }
                }
            });
        if let Err(error) = listens {
            tracing::error!(%error, "this window doesn't hear its host");
        }
    }

    /// Whom to ask for the next program.
    fn host(&mut self) -> std::io::Result<&Speaker> {
        if self.host.is_none() {
            let mut arguments = vec![WATCH_WINDOW_MODE.to_owned()];
            arguments.extend(self.me.arguments.iter().cloned());
            let watcher = Program {
                program: self.me.program.clone(),
                arguments,
            };
            let (socket, own) =
                window_host::start(watcher, Arc::clone(&HANDS), self.watcher.clone())?;
            let (speaker, listener) = window_words::on(socket)?;
            self.listen(listener, Speaks::Host);
            self.host = Some(Host {
                speaker,
                own: Some(own),
            });
        }
        Ok(&self.host.as_ref().expect("set above").speaker)
    }

    fn tell_host(&self, word: Word) {
        if let Some(host) = &self.host {
            tell(&host.speaker, word);
        }
    }

    fn window(&self) -> Word {
        Word::Window(window_words::Window {
            slot: cagents::instance::window_slot().to_owned(),
            arguments: self.me.arguments.clone(),
            follows: self.following.tried(),
        })
    }

    fn ask(&mut self, wanted: follow::Wanted, turn: Arc<follow::Turn>) -> std::io::Result<()> {
        let window = self.window();
        self.next = Some(wanted.program.clone());
        let next = take_over::successor(wanted.program, &self.me);
        self.ask += 1;
        self.asked_run = Some(wanted.run);
        self.crashed = None;
        let ask = Some(self.ask);
        let host = self.host()?;
        host.say(window)?;
        host.say(Word::Replace(next, ask))?;
        self.enter(Stage::Asked(turn));
        Ok(())
    }

    /// What has the window when this program can't go on with what the next
    /// one has written. That one, if only the person was in its way or if this
    /// version can't read it, even if it crashed: this one would surely fail.
    fn opens_anew(&self, withdrawn: bool, readable: bool) -> Program {
        let program = match &self.next {
            Some(next) if !readable || (withdrawn && self.crashed.is_none()) => next,
            _ => &self.me.program,
        };
        Program {
            program: program.clone(),
            arguments: self.me.arguments.clone(),
        }
    }

    /// Lets the service know how the program crashed that was asked for last,
    /// unless another service has come since.
    fn tells_of_successor(&mut self) {
        let tree = self
            .following
            .asked()
            .and_then(follow::Wanted::tree)
            .map(std::path::Path::to_owned);
        if let (Some(tree), Some(how)) = (tree, self.crashed.clone()) {
            self.report_crash(tree, &how);
        }
    }

    fn report_crash(&mut self, tree: PathBuf, how: &str) {
        #[cfg(test)]
        self.reported_crashes.push((tree, how.to_owned()));
        #[cfg(not(test))]
        tell_of_crash(tree, how);
    }

    fn enter(&mut self, stage: Stage) -> u64 {
        let stands_still = matches!(stage, Stage::Leaving { .. });
        STANDS_STILL.store(stands_still, Ordering::Relaxed);
        if stands_still {
            let say = self.say.clone();
            iced::runtime::window::hold_input(move |event| {
                if let Some(Message::Succession(event)) = notices_with(event, true) {
                    let _ = say.try_send(event);
                }
            });
        } else {
            iced::runtime::window::release_input();
        }
        self.stage = stage;
        self.step += 1;
        self.step
    }

    /// Notes that this window presented its first frame and is visible.
    /// Returns whether deferred macOS full-screen takeover should now run.
    fn note_window_presented(&mut self) -> bool {
        self.window_presented = true;
        self.take_ready_takeover_fullscreen()
    }

    /// Notes that waiting for the previous process finished.
    /// Returns whether deferred macOS full-screen takeover should now run.
    fn note_before_ended(&mut self, before_exited: bool) -> bool {
        if !before_exited {
            self.enter_fullscreen_after_takeover = false;
            self.before_exited = false;
            return false;
        }
        self.before_exited = true;
        self.take_ready_takeover_fullscreen()
    }

    fn take_ready_takeover_fullscreen(&mut self) -> bool {
        if self.enter_fullscreen_after_takeover && self.window_presented && self.before_exited {
            self.enter_fullscreen_after_takeover = false;
            true
        } else {
            false
        }
    }

    /// Whether this window is actively queuing, starting, or handing over to
    /// a replacement version's program.
    pub(super) fn is_replacing(&self) -> bool {
        matches!(
            self.stage,
            Stage::Queued | Stage::Asked(_) | Stage::Leaving { .. }
        )
    }

    #[cfg(test)]
    pub(super) fn set_replacing_for_test(&mut self, replacing: bool) {
        self.stage = if replacing {
            Stage::Queued
        } else {
            Stage::Settled
        };
    }

    /// Whether a takeover window is still withheld waiting for visible panes
    /// to show content.
    pub(super) fn has_pending_reveal(&self) -> bool {
        self.pending_reveal.is_some()
    }

    /// Whether the program before, and with it its browser, may still run.
    #[cfg(target_os = "linux")]
    pub(super) fn one_lives_before(&self) -> bool {
        self.before.is_some()
    }

    /// `message`, unless it has to wait until it is known which program the
    /// window belongs to. `main` is the window.
    pub(super) fn admits(&mut self, message: Message, main: Option<window::Id>) -> Option<Message> {
        let Stage::Leaving { since, .. } = &mut self.stage else {
            return Some(message);
        };
        if matches!(message, Message::Succession(_)) {
            return Some(message);
        }
        let closes = closes(&message, main);
        since.push(message);
        if closes {
            // This program sees to it, which may ask something first: only a
            // window that does go says that it closes.
            self.withdraws();
        }
        None
    }

    /// The person still does something in a window that stands still for its
    /// next program, which would never hear of it. What comes after the host's
    /// answer changes nothing: a keeper then gives back the keys it held.
    fn withdraws(&mut self) {
        if let Stage::Leaving {
            answer: Some(_),
            withdrawn,
            ..
        } = &mut self.stage
            && !std::mem::replace(withdrawn, true)
        {
            self.tell_host(Word::Withdraw);
        }
    }

    /// The window goes because it is meant to. Without this, whoever hears
    /// that its program has ended takes it for one that failed, and starts
    /// another one for the window.
    pub(super) fn closes(&mut self) {
        if std::mem::replace(&mut self.closes, true) {
            return;
        }
        self.tell_host(Word::Closing);
        self.leaves_watcher();
    }

    /// This program ends, and needs nobody any more who sees to it.
    fn leaves_watcher(&self) {
        if let Some(watcher) = &self.watcher {
            tell(watcher, Word::Closing);
        }
    }

    pub(super) fn subscription(&self) -> Subscription<Message> {
        struct Source(async_channel::Receiver<Event>);
        impl std::hash::Hash for Source {
            fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
                "window-succession".hash(state);
            }
        }
        if self.hold.is_none() {
            return Subscription::none();
        }
        Subscription::batch([
            Subscription::run_with(Source(self.said.clone()), |source| source.0.clone())
                .map(Message::Succession),
            event::listen_with(|event, _, _| notices(&event)),
        ])
    }
}

impl Drop for State {
    /// Says nothing of the window, which may not close at all: an event loop
    /// that fails drops this too.
    fn drop(&mut self) {
        if matches!(self.stage, Stage::Leaving { .. }) {
            STANDS_STILL.store(false, Ordering::Relaxed);
            iced::runtime::window::release_input();
        }
        if let Some(Host { speaker, own }) = self.host.take() {
            speaker.hang_up();
            // Whether a program that prepares for this window is ended or
            // gets it, somebody has to be left to see to it.
            if let Some(own) = own {
                own.wait();
            }
        }
        if let Some(watcher) = self.watcher.take() {
            watcher.hang_up();
        }
    }
}

#[cfg(not(test))]
fn tell_of_crash(tree: PathBuf, how: &str) {
    let told = cagents::terminal_ipc::local_daemon_socket_path()
        .and_then(|socket| follow::tell_of_crash(socket, tree, how));
    if let Err(error) = told {
        tracing::warn!(%error, "nobody was told of a window's crash");
    }
}

fn tell(speaker: &Speaker, word: Word) {
    if let Err(error) = speaker.say(word) {
        // Its end is heard as well.
        tracing::debug!(%error, "nobody hears what this window says");
    }
}

/// Whether `message` asks for the end of `main`, the window.
fn closes(message: &Message, main: Option<window::Id>) -> bool {
    match message {
        Message::TerminationRequested => true,
        #[cfg(target_os = "macos")]
        Message::MacOsQuitRequested => true,
        Message::WindowCloseRequested(window) => main == Some(*window),
        _ => false,
    }
}

/// Keeps in mind what the person does, for when the window could go to its next
/// program, and answers what the window has to hear of now.
fn notices(event: &iced::Event) -> Option<Message> {
    notices_with(event, STANDS_STILL.load(Ordering::Relaxed))
}

fn notices_with(event: &iced::Event, stands_still: bool) -> Option<Message> {
    if let Some(holds) = hand(event) {
        HANDS.store(holds, Ordering::Relaxed);
    }
    let types = types(event);
    if types {
        *TYPED.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
    }
    let presses = matches!(
        event,
        iced::Event::Mouse(iced::mouse::Event::ButtonPressed(_))
            | iced::Event::Touch(iced::touch::Event::FingerPressed { .. })
    );
    ((types || presses) && stands_still).then_some(Message::Succession(Event::Touched))
}

/// Whether `event` is a key that does something by itself, or text from an
/// input method.
fn types(event: &iced::Event) -> bool {
    use iced::{advanced::input_method, keyboard::key::Named};
    match event {
        iced::Event::Keyboard(keyboard::Event::KeyPressed { key, .. }) => !matches!(
            key,
            keyboard::Key::Named(
                Named::Shift | Named::Control | Named::Alt | Named::AltGraph | Named::Super
            )
        ),
        iced::Event::InputMethod(input_method::Event::Commit(_)) => true,
        _ => false,
    }
}

/// Whether the person holds something after `event`, if it says so.
fn hand(event: &iced::Event) -> Option<bool> {
    use iced::advanced::input_method;
    match event {
        iced::Event::Mouse(iced::mouse::Event::ButtonPressed(_)) => Some(true),
        iced::Event::Mouse(iced::mouse::Event::ButtonReleased(_))
        | iced::Event::Window(window::Event::Unfocused) => Some(false),
        iced::Event::InputMethod(input_method::Event::Preedit(text, _)) => Some(!text.is_empty()),
        iced::Event::InputMethod(input_method::Event::Commit(_) | input_method::Event::Closed) => {
            Some(false)
        }
        _ => None,
    }
}

/// The window as the program before showed it, from what that said of it.
pub fn window_of(facts: &Facts) -> Option<WindowNow> {
    serde_json::from_value(facts.get(WINDOW)?.clone()).ok()
}

/// Message sent once a takeover window has presented its first frame and been
/// made visible.
pub fn window_presented() -> Message {
    Message::Succession(Event::Presented)
}

/// Whether a replacement window taking over with `facts` should defer entering
/// native full screen until after the window is visible and the previous
/// process has exited. Background full-screen windows stay out of full screen
/// so taking over does not yank Space focus away from the active app.
fn should_enter_fullscreen_after_takeover(
    macos: bool,
    facts: &Facts,
    waits_for_before: bool,
) -> bool {
    macos
        && waits_for_before
        && window_of(facts).is_some_and(|window| window.fullscreen && window.focused)
}

impl Cagents {
    /// The window is on screen: from here on it follows its service.
    pub(super) fn begin_succession(&mut self) -> Task<Message> {
        let succession = &mut self.succession;
        if succession.hold.is_none() {
            return Task::none();
        }
        // A keeper starts it again from what it says here.
        succession.tell_host(succession.window());
        if succession.following.follows() {
            let say = succession.say.clone();
            let watches = cagents::terminal_ipc::local_daemon_socket_path().and_then(|socket| {
                follow::watch(socket, move |service| {
                    say.send_blocking(Event::Serves(service)).is_ok()
                })
            });
            if let Err(error) = watches {
                tracing::warn!(%error, "this window stays with its version");
            }
        }
        let reveal = if self.succession.has_pending_reveal() {
            let now = self.maybe_reveal_takeover();
            if self.succession.has_pending_reveal() {
                Task::batch([now, later(TAKEOVER_CONTENT_WAIT, Event::RevealDeadline)])
            } else {
                now
            }
        } else {
            Task::none()
        };
        let Some(before) = self.succession.before else {
            return reveal;
        };
        Task::batch([
            reveal,
            cosmic::task::future(async move {
                let still_running = tokio::task::spawn_blocking(move || {
                    PinnedProcess::open(before)
                        .is_ok_and(|before| matches!(before.wait_for_exit(BEFORE_ENDS), Ok(false)))
                })
                .await
                .unwrap_or(false);
                if still_running {
                    tracing::warn!(before, "the program before still runs");
                }
                Message::Succession(Event::Alone {
                    before_exited: !still_running,
                })
            }),
        ])
    }

    /// Whether this window is actively changing to another version's program on
    /// its own, so the version-mismatch banner shouldn't ask the person to
    /// close and reopen it.
    pub(super) fn succession_changing(&self) -> bool {
        let succession = &self.succession;
        if succession.checking_service.is_some()
            || matches!(
                succession.stage,
                Stage::Queued | Stage::Asked(_) | Stage::Leaving { .. }
            )
            || succession.following.asked().is_some()
        {
            return true;
        }
        // In `Stage::Settled` with a wanted successor: hide the banner only
        // when nothing lasting is holding this window open (a brief pause after
        // a key or a single slow save shouldn't flash the mismatch banner), not
        // when a dirty editor, download, or repeated save failure keeps the
        // window from changing on its own.
        succession.following.wanted().is_some()
            && !self.keeps_program_other_than_typing()
            && succession.save_put_offs <= 1
    }

    /// When the local service starts speaking another protocol, checks right
    /// away whether this window can go to its version rather than waiting for
    /// the watcher's next poll and flashing the version mismatch banner.
    pub(super) fn check_succession_on_daemon_health(
        &mut self,
        previous: &crate::daemon_health::State,
    ) -> Task<Message> {
        let health = &self.daemon_health_ui.health;
        if !matches!(health, crate::daemon_health::State::Incompatible { .. }) {
            self.succession.checking_service = None;
            return Task::none();
        }
        if previous == health
            || crate::device::selected().is_some()
            || self.succession.hold.is_none()
            || !self.succession.following.follows()
            || self.succession_changing()
            || self.succession.following.wanted().is_some()
        {
            return Task::none();
        }
        let Ok(socket) = cagents::terminal_ipc::local_daemon_socket_path() else {
            return Task::none();
        };
        self.succession.service_check += 1;
        let check = self.succession.service_check;
        self.succession.checking_service = Some(check);
        cosmic::task::future(async move {
            let service = tokio::task::spawn_blocking(move || follow::serving_hello(&socket))
                .await
                .ok()
                .flatten();
            Message::Succession(Event::CheckedService(check, service))
        })
    }

    fn service_met(&mut self, service: Hello) -> Task<Message> {
        let succession = &mut self.succession;
        if let Some(how) = succession.after_crash.take()
            && let Some(tree) = succession.following.crashed_before(&service)
        {
            succession.report_crash(tree, &how);
        }
        if self.succession.following.meets(&service) {
            self.succession.looks = 0;
            self.succession.save_put_offs = 0;
            return self.follow();
        }
        Task::none()
    }

    pub(super) fn update_succession(&mut self, event: Event) -> Task<Message> {
        match event {
            Event::Serves(service) => {
                self.succession.checking_service = None;
                return self.service_met(service);
            }
            Event::CheckedService(check, service) => {
                if self.succession.checking_service != Some(check) {
                    return Task::none();
                }
                self.succession.checking_service = None;
                if let Some(service) = service {
                    return self.service_met(service);
                }
            }
            Event::Look(step) if step == self.succession.step => return self.follow(),
            Event::Turn(step, turn) if step == self.succession.step => {
                return self.ask_for_successor(turn);
            }
            Event::Late(step) if step == self.succession.step => {
                tracing::warn!("nothing is heard of this window's next program");
                self.succession.tell_host(Word::Withdraw);
                self.successor_failed();
            }
            // Of a step that is over.
            Event::Look(_) | Event::Turn(..) | Event::Late(_) => {}
            Event::Said(Speaks::Host, word, heard) => return self.host_said(word, heard),
            // It only waits for a while.
            Event::Said(Speaks::Watcher, None, _) => self.succession.watcher = None,
            Event::Said(Speaks::Watcher, Some(Word::End | Word::Leave), _) => {
                return self.commit_application_exit(None);
            }
            Event::Said(Speaks::Watcher, Some(_), _) => {}
            Event::Left(left) => return self.left(left),
            Event::Touched => self.succession.withdraws(),
            Event::RevealDeadline => return self.reveal_takeover_now(),
            Event::Presented => {
                let mut tasks = Vec::new();
                #[cfg(target_os = "macos")]
                if std::mem::take(&mut self.succession.activate_on_macos_after_takeover)
                    && self.window_exit.exit.is_none()
                    && let Some(window) = self.core.main_window_id()
                {
                    tasks.push(macos_window::present(window));
                }
                if self.succession.note_window_presented() {
                    tasks.push(self.enter_takeover_fullscreen());
                }
                if !tasks.is_empty() {
                    return Task::batch(tasks);
                }
            }
            Event::Alone { before_exited } => {
                self.succession.before = None;
                let fullscreen = if self.succession.note_before_ended(before_exited) {
                    self.enter_takeover_fullscreen()
                } else {
                    Task::none()
                };
                #[cfg(target_os = "linux")]
                return Task::batch([fullscreen, self.browser_factory_task()]);
                #[cfg(not(target_os = "linux"))]
                return fullscreen;
            }
        }
        Task::none()
    }

    /// Reveals a withheld takeover window once every visible pane has content
    /// (or has settled on an error). Called at startup and after each update
    /// while a reveal is pending.
    pub(super) fn maybe_reveal_takeover(&mut self) -> Task<Message> {
        if !self.succession.has_pending_reveal() || self.visible_panes_opening() {
            return Task::none();
        }
        self.reveal_takeover_now()
    }

    /// Reveals the withheld takeover window immediately, announcing
    /// [`Word::Show`] and releasing held store writes once its first visible
    /// frame actually presents.
    fn reveal_takeover_now(&mut self) -> Task<Message> {
        let Some(reveal) = self.succession.pending_reveal.take() else {
            return Task::none();
        };
        let TakeoverReveal {
            window,
            mode,
            host,
            release_writes,
            ..
        } = reveal;
        let (presented_tx, presented_rx) = tokio::sync::oneshot::channel();
        iced::runtime::frame::after_next(window, move || {
            let _ = host.say(Word::Show);
            if let Some(release) = release_writes {
                release.release();
            }
            let _ = presented_tx.send(());
        });
        let show = iced::window::set_mode(window, mode);
        let presented = iced::Task::future(presented_rx).then(|presented| {
            if presented.is_ok() {
                iced::Task::done(cosmic::Action::App(window_presented()))
            } else {
                iced::Task::none()
            }
        });
        Task::batch([show, presented])
    }

    fn enter_takeover_fullscreen(&self) -> Task<Message> {
        if self.window_exit.exit.is_some() {
            return Task::none();
        }
        #[cfg(target_os = "macos")]
        if let Some(window) = self.core.main_window_id() {
            return macos_window::enter_fullscreen(window);
        }
        Task::none()
    }

    /// Goes to the program that is wanted now, from wherever the wish before
    /// has led.
    fn follow(&mut self) -> Task<Message> {
        match self.succession.stage {
            // What is wanted by then is looked at when this is over.
            Stage::Leaving { .. } => return Task::none(),
            Stage::Asked(_) => {
                self.succession.tell_host(Word::Withdraw);
            }
            Stage::Settled | Stage::Queued => {}
        }
        self.succession.enter(Stage::Settled);
        if self.succession.following.wanted().is_none() || self.window_exit.exit.is_some() {
            return Task::none();
        }
        if self.keeps_program() {
            return self.follow_later();
        }
        let step = self.succession.enter(Stage::Queued);
        let say = self.succession.say.clone();
        let queued = follow::turn(self.refresh_ui.focused, move |turn| {
            // A turn nobody waits for any more ends right here.
            let _ = say.send_blocking(Event::Turn(step, Arc::new(turn)));
        });
        if let Err(error) = queued {
            tracing::warn!(%error, "this window doesn't get its turn");
            return self.follow_later();
        }
        Task::none()
    }

    /// Whether the person would lose something with this program that isn't
    /// carried over, or a change is under way that has to end here.
    fn keeps_program(&self) -> bool {
        self.keeps_program_other_than_typing()
            // Otherwise it would go in the middle of a word.
            || TYPED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_some_and(|typed| typed.elapsed() < TYPES)
    }

    fn keeps_program_other_than_typing(&self) -> bool {
        self.window_exit.update_prepared
            || self.window_exit.exit.is_some()
            || self.update_ui.updating()
            || self.changes_under_way()
            || self.chat_ui.dictation.listening()
            || self.a_download_holds_a_file()
            // The next program opens files while this one still runs, and only
            // finds the copies of unsaved text that a program left behind.
            || self.cards.values().any(|runtime| match runtime {
                CardRuntime::Repository(editor) => editor.is_dirty(),
                CardRuntime::Terminal(terminal) => terminal.typing_waiting(),
                _ => false,
            })
            || self
                .window_update_blocker()
                .inspect(|why| tracing::debug!(%why, "this window keeps its program for now"))
                .is_some()
    }

    #[cfg(target_os = "linux")]
    fn a_download_holds_a_file(&self) -> bool {
        self.browser_downloads.hold_a_file()
    }

    #[cfg(not(target_os = "linux"))]
    fn a_download_holds_a_file(&self) -> bool {
        false
    }

    fn follow_later(&mut self) -> Task<Message> {
        let step = self.succession.enter(Stage::Settled);
        let wait = LOOK
            .saturating_mul(1 << self.succession.looks.min(4))
            .min(LOOK_LATER);
        self.succession.looks += 1;
        later(wait, Event::Look(step))
    }

    fn ask_for_successor(&mut self, turn: Arc<follow::Turn>) -> Task<Message> {
        if self.keeps_program() {
            return self.follow_later();
        }
        let Some(wanted) = self.succession.following.asks() else {
            return Task::none();
        };
        tracing::info!(program = %wanted.program.display(), "this window goes to another version");
        // Little is left to save by the time that program is ready.
        self.persist();
        let saves = self.save_settings_task(false);
        if let Err(error) = self.succession.ask(wanted, turn) {
            tracing::warn!(%error, "this window can't ask for its next program");
            self.successor_failed();
            return saves;
        }
        let step = self.succession.step;
        Task::batch([saves, later(LATE, Event::Late(step))])
    }

    /// Puts off a hand-over whose save failed or ran out of time, up to
    /// [`MAX_SAVE_PUT_OFFS`] times for one run of the service.
    fn put_off_save(&mut self) -> Task<Message> {
        self.succession.save_put_offs += 1;
        if self.succession.save_put_offs > MAX_SAVE_PUT_OFFS {
            self.successor_failed();
            return self.follow();
        }
        self.succession.following.calls_off();
        self.follow_later()
    }

    /// Nothing comes of what was asked for, and it isn't asked for again.
    fn successor_failed(&mut self) {
        self.succession.asked_run = None;
        self.succession.following.failed();
        self.succession.enter(Stage::Settled);
    }

    fn host_said(&mut self, word: Option<Word>, heard: Instant) -> Task<Message> {
        let succession = &mut self.succession;
        if let Some(Word::LetGo(Some(ask)) | Word::Stay(Some(ask), _)) = word
            && ask != succession.ask
        {
            // About a program this window has taken back its wish for.
            return Task::none();
        }
        match (&mut succession.stage, word) {
            (Stage::Asked(_), Some(Word::LetGo(_))) => return self.let_go(heard),
            // It hasn't heard yet that nobody wants it any more. Saying
            // nothing, this program would be ended as one that hangs.
            (Stage::Settled | Stage::Queued, Some(Word::LetGo(_))) => {
                succession.tell_host(Word::Withdraw);
            }
            (Stage::Leaving { answer, .. }, Some(Word::End)) => {
                if let Some(answer) = answer.take() {
                    let _ = answer.send(Answer::End);
                }
            }
            (Stage::Leaving { answer, .. }, Some(Word::Stay(_, crashed))) => {
                if let Some(answer) = answer.take() {
                    let _ = answer.send(Answer::Stay);
                }
                succession.crashed = crashed;
                succession.tells_of_successor();
            }
            (Stage::Asked(_), Some(Word::Stay(_, crashed))) => {
                succession.crashed = crashed;
                succession.tells_of_successor();
                self.successor_failed();
            }
            // A crash from the attempt that was just put off locally arrived
            // right after `Event::Left(How::PutOff)` moved out of `Leaving`.
            (Stage::Settled | Stage::Queued, Some(Word::Stay(_, Some(crashed)))) => {
                if let Some(run) = succession.asked_run.take()
                    && let Some(tree) = succession.following.failed_run(run)
                {
                    succession.report_crash(tree, &crashed);
                    succession.crashed = Some(crashed);
                    succession.enter(Stage::Settled);
                }
            }
            (_, Some(Word::End)) => return self.commit_application_exit(None),
            (_, Some(Word::Leave)) => return self.update(Message::TerminationRequested),
            (_, Some(Word::Failed(why))) => {
                tracing::warn!(%why, "this window's host can't go on");
            }
            (_, Some(_)) => {}
            (_, None) => return self.host_ended(),
        }
        Task::none()
    }

    /// Without a keeper it was a thread of this program, and another one is
    /// started when it is needed. The picture of a window behind a keeper is
    /// gone with it.
    fn host_ended(&mut self) -> Task<Message> {
        let keeper = self
            .succession
            .host
            .take()
            .is_some_and(|host| host.own.is_none());
        match &mut self.succession.stage {
            Stage::Leaving { answer, .. } => {
                if let Some(answer) = answer.take() {
                    let _ = answer.send(Answer::Stay);
                }
            }
            Stage::Asked(_) => self.successor_failed(),
            Stage::Settled | Stage::Queued => {}
        }
        if keeper {
            return self.update(Message::TerminationRequested);
        }
        Task::none()
    }

    /// The next program is ready. Whatever happens in the window from here on
    /// waits for it to be this program's again.
    fn let_go(&mut self, heard: Instant) -> Task<Message> {
        let until = heard + leave::SAVED;
        if self.keeps_program() {
            self.succession.tell_host(Word::Withdraw);
            self.succession.following.calls_off();
            return self.follow_later();
        }
        if Instant::now() >= until {
            tracing::warn!("this window keeps its program, as let_go was handled too late");
            self.succession.tell_host(Word::Withdraw);
            return self.put_off_save();
        }
        self.fold_settings_drafts();
        self.persist();
        self.pull_request_memory.flush();
        let facts = Facts::from_iter([
            (
                WINDOW.to_owned(),
                serde_json::to_value(self.window_now()).unwrap_or_default(),
            ),
            (PROCESS.to_owned(), std::process::id().into()),
        ]);
        let save = self.capture_update_save();
        let settings_matter = self.unsaved_setting().is_some();
        let succession = &mut self.succession;
        let (answer, answers) = mpsc::channel();
        let leaving = match (save, &self.session, &succession.hold, &succession.host) {
            (Ok(save), Some(session), Some(hold), Some(host)) => Ok(Leaving {
                until,
                save,
                settings_matter,
                store: session.operation_store(),
                carried: self.carried.barrier(),
                carried_files: self.carried.files(),
                hold: Arc::clone(hold),
                opening: succession.opening.clone(),
                host: host.speaker.clone(),
                facts,
                answer: answers,
            }),
            (Err(error), ..) => Err(error),
            _ => Err("it keeps nothing".to_owned()),
        };
        let say = succession.say.clone();
        let leaves = leaving.and_then(|leaving| {
            std::thread::Builder::new()
                .name("window-leaves".into())
                .spawn(move || {
                    let _ = say.send_blocking(Event::Left(leaving.run()));
                })
                .map_err(|error| error.to_string())
        });
        if let Err(error) = leaves {
            tracing::warn!(%error, "this window can't be let go");
            self.succession.tell_host(Word::Withdraw);
            self.successor_failed();
            return Task::none();
        }
        let Stage::Asked(turn) = std::mem::take(&mut succession.stage) else {
            unreachable!("only a window that asked lets go");
        };
        succession.enter(Stage::Leaving {
            _turn: turn,
            answer: Some(answer),
            since: Vec::new(),
            withdrawn: false,
        });
        Task::none()
    }

    fn left(&mut self, Left { settings, how }: Left) -> Task<Message> {
        let (since, withdrawn) = match std::mem::take(&mut self.succession.stage) {
            Stage::Leaving {
                since, withdrawn, ..
            } => (since, withdrawn),
            _ => (Vec::new(), false),
        };
        let main = self.core.main_window_id();
        let closes = since.iter().any(|message| closes(message, main));
        match how {
            How::Kept | How::PutOff => {
                self.settle_settings_save(settings);
                // In the order it came, as if this program had been busy.
                let since =
                    iced::Task::stream(iced::futures::stream::iter(since)).map(cosmic::Action::App);
                let no_crash = self.succession.crashed.is_none();
                since.chain(if withdrawn && no_crash {
                    // It may yet stay open.
                    self.succession.following.calls_off();
                    Task::batch([self.follow_later(), self.resume_workspace_reattach()])
                } else if how == How::PutOff && no_crash {
                    Task::batch([self.put_off_save(), self.resume_workspace_reattach()])
                } else {
                    self.successor_failed();
                    Task::batch([self.follow(), self.resume_workspace_reattach()])
                })
            }
            How::Replaced => {
                self.succession.leaves_watcher();
                self.end_at_once()
            }
            How::Taken => {
                self.succession.closes();
                self.end_at_once()
            }
            How::Lost { .. } if closes => {
                self.succession.closes();
                self.end_at_once()
            }
            How::Lost { readable } => {
                let keeper = (self.succession.host.as_ref()).is_some_and(|host| host.own.is_none());
                if keeper {
                    self.succession.tell_host(Word::Again);
                } else {
                    let again = window_host::start_again(
                        &self.succession.opens_anew(withdrawn, readable),
                        self.succession.following.tried(),
                        self.succession.crashed.as_deref(),
                    );
                    if let Err(error) = again {
                        tracing::error!(%error, "could not start this window's program again");
                    }
                    self.succession.closes();
                }
                self.end_at_once()
            }
        }
    }

    /// Everything this program owed is on disk, and the window is no longer
    /// its own: an orderly end would write to what another one has.
    fn end_at_once(&mut self) -> ! {
        self.lsp_ui.shutdown();
        drop(cagents::device::Cleanup);
        // SAFETY: _exit takes a scalar, and runs nothing of this process.
        unsafe { libc::_exit(0) }
    }
}

fn later(wait: Duration, event: Event) -> Task<Message> {
    cosmic::task::future(async move {
        tokio::time::sleep(wait).await;
        Message::Succession(event)
    })
}

#[cfg(test)]
mod tests {
    use cosmic::iced::futures::StreamExt as _;

    use super::super::tests::alt_tab_test_app;
    use super::*;

    /// `app` while its window is let go, and its host's ears.
    fn leaves(app: &mut Cagents) -> Listener {
        let (mine, host) = window_words::pair().unwrap();
        let (speaker, _) = window_words::on(mine).unwrap();
        app.succession.host = Some(Host { speaker, own: None });
        app.succession.enter(Stage::Leaving {
            _turn: Arc::default(),
            answer: Some(mpsc::channel().0),
            since: Vec::new(),
            withdrawn: false,
        });
        window_words::on(host).unwrap().1
    }

    fn word(host: &mut Listener) -> Option<Word> {
        match host.hear(Some(Instant::now())) {
            Heard::Word(word, _) => Some(word),
            _ => None,
        }
    }

    /// A close may lead to a question the person answers with no, and a crash
    /// after that must not pass for a window that was closed.
    #[test]
    fn closing_a_window_that_is_let_go_keeps_it_and_closes_it_here() {
        let main = window::Id::unique();
        for close in [
            Message::WindowCloseRequested(main),
            Message::TerminationRequested,
        ] {
            let (mut app, _) = alt_tab_test_app();
            app.core.set_main_window_id(Some(main));
            let mut host = leaves(&mut app);
            drop(app.update(close));
            assert_eq!(word(&mut host), Some(Word::Withdraw));
            assert!(app.window_exit.exit.is_none());

            let since = app.left(Left {
                settings: Err("nothing to save".into()),
                how: How::Kept,
            });
            let mut since = iced::runtime::task::into_stream(since).unwrap();
            let first = iced::futures::executor::block_on(since.next());
            let Some(iced::runtime::Action::Output(cosmic::Action::App(first))) = first else {
                panic!("what the person did meanwhile is lost");
            };
            assert!(closes(&first, Some(main)));
            assert_eq!(word(&mut host), None);

            drop(app.update(first));
            app.succession.closes();
            assert_eq!(word(&mut host), Some(Word::Closing));
            assert_eq!(word(&mut host), None);
        }
    }

    /// Its next program would never hear of it.
    #[test]
    fn what_the_person_does_in_a_window_that_stands_still_keeps_it() {
        use keyboard::key::{Named, NativeCode, Physical};
        let press = |key: keyboard::Key| {
            iced::Event::Keyboard(keyboard::Event::KeyPressed {
                modified_key: key.clone(),
                key,
                physical_key: Physical::Unidentified(NativeCode::Unidentified),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            })
        };
        assert!(types(&press(keyboard::Key::Character("a".into()))));
        assert!(!types(&press(keyboard::Key::Named(Named::Shift))));

        let (mut app, _) = alt_tab_test_app();
        let mut host = leaves(&mut app);
        for _ in 0..2 {
            drop(app.update(Message::Succession(Event::Touched)));
        }
        assert_eq!(word(&mut host), Some(Word::Withdraw));
        assert_eq!(word(&mut host), None);
        drop(app.left(Left {
            settings: Err("nothing to save".into()),
            how: How::Kept,
        }));
        assert!(matches!(app.succession.stage, Stage::Settled));
        assert_eq!(app.succession.looks, 1, "it goes to its program later");
    }

    /// Otherwise a program that crashes would be tried again each time the
    /// person had typed while it did.
    #[test]
    fn keys_that_a_keeper_gives_back_dont_ask_for_a_failed_program_again() {
        let (mut app, _) = alt_tab_test_app();
        let mut host = leaves(&mut app);
        drop(app.host_said(
            Some(Word::Stay(None, Some("it crashed".into()))),
            Instant::now(),
        ));
        drop(app.update(Message::Succession(Event::Touched)));
        assert_eq!(word(&mut host), None);
        drop(app.left(Left {
            settings: Err("nothing to save".into()),
            how: How::Kept,
        }));
        assert_eq!(app.succession.looks, 0, "it stays with this program");
    }

    /// The next program has changed what this one saved, and doesn't have the
    /// window after all.
    #[test]
    fn a_window_that_is_opened_anew_gets_the_program_that_can_go_on() {
        let program = |version: &str| PathBuf::from(format!("/versions/{version}/bin/cagents-ui"));
        let mut state = State::default();
        state.me = Program {
            program: program("1"),
            arguments: vec!["--window".into(), "primary".into()],
        };
        state.next = Some(program("2"));
        let opens = |state: &State, withdrawn, readable| {
            let opened = state.opens_anew(withdrawn, readable);
            assert_eq!(opened.arguments, state.me.arguments);
            opened.program
        };
        assert_eq!(opens(&state, true, true), program("2"), "called off");
        assert_eq!(opens(&state, false, true), program("1"), "too slow");
        assert_eq!(opens(&state, false, false), program("2"), "too slow");

        state.crashed = Some("its window ended before its first picture".into());
        assert_eq!(opens(&state, true, true), program("1"), "crashed");
        assert_eq!(opens(&state, false, false), program("2"), "crashed");
    }

    /// An event loop that fails drops the application as well, and whoever
    /// sees to the window then starts another program for it.
    #[test]
    fn a_window_says_that_it_closes_only_if_it_does() {
        for closes in [false, true] {
            let (mut app, _) = alt_tab_test_app();
            let (mine, watcher) = window_words::pair().unwrap();
            app.succession.watcher = Some(window_words::on(mine).unwrap().0);
            let mut watcher = window_words::on(watcher).unwrap().1;
            if closes {
                drop(app.commit_application_exit(None));
            }
            drop(app);
            let soon = Instant::now() + cagents::test_timing::EVENTUALLY;
            match watcher.hear(Some(soon)) {
                Heard::Word(Word::Closing, _) => assert!(closes),
                Heard::End => assert!(!closes),
                other => panic!("expected an end, not {other:?}"),
            }
        }
    }

    /// Another surface of this window, such as a menu, is no reason to stay.
    #[test]
    fn what_happens_while_a_window_is_let_go_waits_in_order() {
        let (mut app, _) = alt_tab_test_app();
        app.core.set_main_window_id(Some(window::Id::unique()));
        let mut host = leaves(&mut app);
        let menu = window::Id::unique();
        drop(app.update(Message::WindowCloseRequested(menu)));
        drop(app.update(Message::LifecycleSweep));
        assert_eq!(word(&mut host), None);
        let Stage::Leaving { since, .. } = &app.succession.stage else {
            panic!("the window is no longer let go");
        };
        assert!(matches!(
            since[..],
            [Message::WindowCloseRequested(window), Message::LifecycleSweep] if window == menu
        ));
    }

    /// Keys pressed while the window stands still are held by the shell so
    /// controlled one-line fields do not overwrite earlier keys against a
    /// frozen view, while still withdrawing the hand-over at once.
    #[test]
    fn standing_still_holds_input_until_the_window_resumes_and_withdraws_on_key() {
        use keyboard::key::{Code, Named, Physical};

        let (mut app, _) = alt_tab_test_app();
        assert!(!iced::runtime::window::is_holding_input());
        let mut host = leaves(&mut app);
        assert!(iced::runtime::window::is_holding_input());

        // A bare modifier does not withdraw the hand-over.
        let shift = iced::Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(Named::Shift),
            modified_key: keyboard::Key::Named(Named::Shift),
            physical_key: Physical::Code(Code::ShiftLeft),
            location: keyboard::Location::Left,
            modifiers: keyboard::Modifiers::SHIFT,
            text: None,
            repeat: false,
        });
        iced::runtime::window::observe_held_input(&shift);
        assert!(app.succession.said.try_recv().is_err());

        // A typed key notifies `Event::Touched` so the window withdraws at once.
        let press_a = iced::Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Character("a".into()),
            modified_key: keyboard::Key::Character("a".into()),
            physical_key: Physical::Code(Code::KeyA),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: Some("a".into()),
            repeat: false,
        });
        iced::runtime::window::observe_held_input(&press_a);
        let touched = app
            .succession
            .said
            .try_recv()
            .expect("held key must signal Event::Touched");
        assert!(matches!(touched, Event::Touched));
        drop(app.update(Message::Succession(touched)));
        assert_eq!(word(&mut host), Some(Word::Withdraw));

        drop(app.left(Left {
            settings: Err("nothing to save".into()),
            how: How::Kept,
        }));
        assert!(!iced::runtime::window::is_holding_input());
    }

    #[test]
    fn dropping_a_standing_still_window_releases_held_input() {
        let (mut app, _) = alt_tab_test_app();
        let _host = leaves(&mut app);
        assert!(iced::runtime::window::is_holding_input());
        drop(app);
        assert!(!iced::runtime::window::is_holding_input());
    }

    /// When a button press is followed by Unfocused while standing still,
    /// Unfocused stays ordered after the press so HANDS clears immediately and
    /// does not get stuck true after ordered replay.
    #[test]
    fn button_press_then_unfocused_while_standing_still_clears_hands_after_replay() {
        let (mut app, _) = alt_tab_test_app();
        let _host = leaves(&mut app);

        let press =
            iced::Event::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left));
        let unfocused = iced::Event::Window(window::Event::Unfocused);

        iced::runtime::window::observe_held_input(&press);
        assert!(HANDS.load(Ordering::Relaxed));
        iced::runtime::window::observe_held_input(&unfocused);
        assert!(!HANDS.load(Ordering::Relaxed));

        drop(app.left(Left {
            settings: Err("nothing to save".into()),
            how: How::Kept,
        }));
        assert!(!iced::runtime::window::is_holding_input());

        // Ordered replay broadcasts the press first, then Unfocused. Whether
        // this window stands still is asked of this thread: `STANDS_STILL` is
        // the process's, and another test's window may be let go meanwhile.
        // No other test presses a button, so only this one writes `HANDS`.
        let stands_still = iced::runtime::window::is_holding_input();
        assert!(notices_with(&press, stands_still).is_none());
        assert!(HANDS.load(Ordering::Relaxed));
        assert!(notices_with(&unfocused, stands_still).is_none());
        assert!(!HANDS.load(Ordering::Relaxed));
    }

    #[test]
    fn takeover_fullscreen_decision_only_defers_for_focused_fullscreen_macos_takeover() {
        let fullscreen_focused = Facts::from_iter([(
            WINDOW.to_owned(),
            serde_json::to_value(WindowNow {
                fullscreen: true,
                focused: true,
                ..WindowNow::default()
            })
            .unwrap(),
        )]);
        let fullscreen_background = Facts::from_iter([(
            WINDOW.to_owned(),
            serde_json::to_value(WindowNow {
                fullscreen: true,
                focused: false,
                ..WindowNow::default()
            })
            .unwrap(),
        )]);
        let windowed_facts = Facts::from_iter([(
            WINDOW.to_owned(),
            serde_json::to_value(WindowNow {
                fullscreen: false,
                focused: true,
                ..WindowNow::default()
            })
            .unwrap(),
        )]);
        let empty = Facts::new();

        assert!(should_enter_fullscreen_after_takeover(
            true,
            &fullscreen_focused,
            true
        ));
        assert!(
            !should_enter_fullscreen_after_takeover(true, &fullscreen_background, true),
            "background fullscreen takeover must not steal macOS Space focus"
        );
        assert!(!should_enter_fullscreen_after_takeover(
            true,
            &windowed_facts,
            true
        ));
        assert!(!should_enter_fullscreen_after_takeover(true, &empty, true));
        assert!(!should_enter_fullscreen_after_takeover(
            true,
            &fullscreen_focused,
            false
        ));
        assert!(!should_enter_fullscreen_after_takeover(
            false,
            &fullscreen_focused,
            true
        ));
    }

    #[test]
    fn takeover_fullscreen_waits_for_both_presentation_and_previous_process_exit() {
        // Predecessor exits early before the replacement window presents its
        // first frame: entering full screen waits until presentation arrives.
        let mut early_exit = State::default();
        early_exit.enter_fullscreen_after_takeover = true;
        assert!(
            !early_exit.note_before_ended(true),
            "must not enter full screen while the window is still hidden"
        );
        assert!(early_exit.enter_fullscreen_after_takeover);
        assert!(
            early_exit.note_window_presented(),
            "enters full screen once the first frame presents"
        );
        assert!(
            !early_exit.note_window_presented(),
            "entering full screen runs at most once"
        );

        // Normal ordering: window presents first, then predecessor exits.
        let mut presented_first = State::default();
        presented_first.enter_fullscreen_after_takeover = true;
        assert!(!presented_first.note_window_presented());
        assert!(presented_first.note_before_ended(true));
        assert!(!presented_first.note_before_ended(true));

        // Timed-out predecessor clears the pending request even after presentation.
        let mut timed_out = State::default();
        timed_out.enter_fullscreen_after_takeover = true;
        assert!(!timed_out.note_before_ended(false));
        assert!(!timed_out.enter_fullscreen_after_takeover);
        assert!(!timed_out.note_window_presented());

        // End-to-end event ordering on Cagents: early Event::Alone waits for Event::Presented.
        let (mut app, _) = alt_tab_test_app();
        let main = window::Id::RESERVED;
        app.core.set_main_window_id(Some(main));
        app.succession.before = Some(42);
        app.succession.enter_fullscreen_after_takeover = true;
        let early = app.update_succession(Event::Alone {
            before_exited: true,
        });
        assert_eq!(app.succession.before, None);
        assert!(
            app.succession.enter_fullscreen_after_takeover,
            "deferred fullscreen stays pending until the window presents"
        );
        #[cfg(target_os = "macos")]
        assert_eq!(early.units(), 0);
        #[cfg(not(target_os = "macos"))]
        drop(early);

        let task = app.update_succession(Event::Presented);
        assert!(!app.succession.enter_fullscreen_after_takeover);
        #[cfg(target_os = "macos")]
        {
            use iced::runtime::{Action, window::Action as WindowAction};
            let mut stream = iced::runtime::task::into_stream(task).expect("fullscreen task");
            let first = iced::futures::executor::block_on(stream.next());
            assert!(matches!(
                first,
                Some(Action::Window(WindowAction::RunWithHandle(id, _))) if id == main
            ));
        }
        #[cfg(not(target_os = "macos"))]
        drop(task);
    }

    fn installed_versions(names: &[&str]) -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        for name in names {
            let bin = root.path().join(name).join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let program = bin.join("cagents-ui");
            std::fs::write(&program, "").unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        root
    }

    fn serving_version(root: &tempfile::TempDir, name: &str, pid: u32) -> Hello {
        Hello {
            tree: Some(root.path().join(name)),
            pid,
            serving: true,
            ..Hello::default()
        }
    }

    #[test]
    fn a_failed_or_slow_save_puts_off_the_change_with_backoff_instead_of_stopping_it() {
        let versions = installed_versions(&["1", "2"]);
        let (mut app, _) = alt_tab_test_app();
        app.succession.following = Following::new(Some(versions.path().join("1")), None);
        assert!(
            app.succession
                .following
                .meets(&serving_version(&versions, "2", 10))
        );

        // First failed/slow save puts off the same service run with backoff.
        assert!(app.succession.following.asks().is_some());
        let _host = leaves(&mut app);
        drop(app.left(Left {
            settings: Err("nothing to save".into()),
            how: How::PutOff,
        }));
        assert!(matches!(app.succession.stage, Stage::Settled));
        assert_eq!(app.succession.looks, 1);
        assert_eq!(app.succession.following.tried(), None);
        assert!(app.succession.following.wanted().is_some());

        // Repeated save failure backs off further and eventually gives up so a
        // broken disk does not spawn and kill successors forever.
        for attempt in 2..=MAX_SAVE_PUT_OFFS {
            assert!(app.succession.following.asks().is_some());
            let _host = leaves(&mut app);
            drop(app.left(Left {
                settings: Err("nothing to save".into()),
                how: How::PutOff,
            }));
            assert_eq!(app.succession.looks, attempt);
            assert!(app.succession.following.wanted().is_some());
        }
        assert!(app.succession.following.asks().is_some());
        let _host = leaves(&mut app);
        drop(app.left(Left {
            settings: Err("nothing to save".into()),
            how: How::PutOff,
        }));
        assert_eq!(app.succession.following.wanted(), None);
        assert_eq!(app.succession.following.tried(), Some(10));

        // A new service run resets the put-off count, and a concurrent crash
        // (either before or right after `How::PutOff`) stops retries and
        // records the crash without hitting a live daemon socket.
        assert!(
            app.succession
                .following
                .meets(&serving_version(&versions, "2", 11))
        );
        app.succession.save_put_offs = 0;
        let wanted = app.succession.following.asks().unwrap();
        app.succession.ask = 1;
        app.succession.asked_run = Some(wanted.run);
        let _host = leaves(&mut app);
        drop(app.left(Left {
            settings: Err("nothing to save".into()),
            how: How::PutOff,
        }));
        assert!(app.succession.following.wanted().is_some());
        drop(app.host_said(
            Some(Word::Stay(Some(1), Some("it crashed".into()))),
            Instant::now(),
        ));
        assert_eq!(app.succession.following.wanted(), None);
        assert_eq!(app.succession.following.tried(), Some(11));
        assert_eq!(
            app.succession.reported_crashes,
            vec![(versions.path().join("2"), "it crashed".to_owned())]
        );
    }

    #[test]
    fn the_save_limit_counts_from_when_let_go_arrived() {
        // The listener stamps the arrival instant before the UI loop handles it.
        let (mine, host_end) = window_words::pair().unwrap();
        let (host_speaker, _) = window_words::on(host_end).unwrap();
        let (_, mine_listener) = window_words::on(mine).unwrap();
        let state = State::default();
        state.listen(mine_listener, Speaks::Host);
        let sent_at = Instant::now();
        host_speaker.say(Word::LetGo(Some(1))).unwrap();
        let deadline = Instant::now() + cagents::test_timing::EVENTUALLY;
        while state.said.is_empty() {
            assert!(Instant::now() < deadline, "listener did not deliver let_go");
            std::thread::sleep(Duration::from_millis(5));
        }
        let arrived_before = Instant::now();
        std::thread::sleep(Duration::from_millis(30));
        let handled_at = Instant::now();
        let event = state.said.recv_blocking().unwrap();
        let Event::Said(Speaks::Host, Some(Word::LetGo(Some(1))), heard) = event else {
            panic!("expected stamped LetGo, not {event:?}");
        };
        assert!(heard >= sent_at);
        assert!(heard <= arrived_before);
        assert!(handled_at > arrived_before);

        // A `let_go` that arrived `leave::SAVED` ago withdraws and puts off at
        // once instead of starting a fresh save window.
        let versions = installed_versions(&["1", "2"]);
        let (mut app, _) = alt_tab_test_app();
        app.succession.following = Following::new(Some(versions.path().join("1")), None);
        assert!(
            app.succession
                .following
                .meets(&serving_version(&versions, "2", 10))
        );
        assert!(app.succession.following.asks().is_some());
        let (mine, host_end) = window_words::pair().unwrap();
        let (speaker, _) = window_words::on(mine).unwrap();
        let (_, mut host) = window_words::on(host_end).unwrap();
        app.succession.host = Some(Host { speaker, own: None });
        app.succession.ask = 1;
        app.succession.enter(Stage::Asked(Arc::default()));

        drop(app.host_said(Some(Word::LetGo(Some(1))), Instant::now() - leave::SAVED));
        assert_eq!(word(&mut host), Some(Word::Withdraw));
        assert!(matches!(app.succession.stage, Stage::Settled));
        assert_eq!(app.succession.looks, 1);
        assert!(app.succession.following.wanted().is_some());
    }

    #[test]
    fn the_version_mismatch_banner_stays_hidden_while_the_window_changes_by_itself() {
        let versions = installed_versions(&["1", "2"]);
        let (mut app, _) = alt_tab_test_app();
        let since = std::time::SystemTime::UNIX_EPOCH;
        let incompatible = crate::daemon_health::State::Incompatible {
            since,
            actual: crate::terminal_ipc::PROTOCOL_VERSION + 1,
        };
        app.daemon_health_ui.health = incompatible.clone();

        // Without succession, the mismatch banner is shown.
        assert!(app.own_daemon_health_banner().is_some());

        // While checking a newly incompatible service, the banner stays hidden.
        app.succession.following = Following::new(Some(versions.path().join("1")), None);
        app.succession.checking_service = Some(1);
        assert!(app.own_daemon_health_banner().is_none());

        // If the check finds no runnable successor, the banner appears.
        drop(app.update_succession(Event::CheckedService(1, None)));
        assert!(app.own_daemon_health_banner().is_some());

        // Once the window knows it will follow a new service run, the banner
        // stays hidden across queued, asked, leaving, and deferred stages.
        assert!(
            app.succession
                .following
                .meets(&serving_version(&versions, "2", 10))
        );
        assert!(app.own_daemon_health_banner().is_none());
        app.succession.enter(Stage::Queued);
        assert!(app.own_daemon_health_banner().is_none());
        assert!(app.succession.following.asks().is_some());
        app.succession.enter(Stage::Asked(Arc::default()));
        assert!(app.own_daemon_health_banner().is_none());
        let _host = leaves(&mut app);
        assert!(app.own_daemon_health_banner().is_none());

        // Other outages still show their banner even while changing.
        app.daemon_health_ui.health = crate::daemon_health::State::Unreachable { since };
        assert!(app.own_daemon_health_banner().is_some());
        app.daemon_health_ui.health = incompatible;

        // If succession gives up on this service run, the banner comes back.
        drop(app.left(Left {
            settings: Err("nothing to save".into()),
            how: How::Kept,
        }));
        assert!(app.own_daemon_health_banner().is_some());

        // While held back by `keeps_program()` or repeated save failures in
        // `Stage::Settled`, the banner is shown rather than hidden indefinitely.
        assert!(
            app.succession
                .following
                .meets(&serving_version(&versions, "2", 11))
        );
        app.succession.save_put_offs = 0;
        assert!(app.own_daemon_health_banner().is_none());
        app.window_exit.update_prepared = true;
        assert!(app.keeps_program());
        assert!(app.own_daemon_health_banner().is_some());
        app.window_exit.update_prepared = false;
        app.succession.save_put_offs = 2;
        assert!(app.own_daemon_health_banner().is_some());
    }

    #[test]
    fn stale_service_checks_are_ignored_after_serves_or_recovery() {
        let versions = installed_versions(&["1", "2", "3"]);
        let (mut app, _) = alt_tab_test_app();
        app.succession.following = Following::new(Some(versions.path().join("1")), None);

        // A check superseded by `Responsive` cannot overwrite `following`.
        app.succession.checking_service = Some(1);
        app.daemon_health_ui.health = crate::daemon_health::State::Responsive;
        drop(
            app.check_succession_on_daemon_health(&crate::daemon_health::State::Incompatible {
                since: std::time::SystemTime::UNIX_EPOCH,
                actual: crate::terminal_ipc::PROTOCOL_VERSION + 1,
            }),
        );
        assert_eq!(app.succession.checking_service, None);
        drop(app.update_succession(Event::CheckedService(
            1,
            Some(serving_version(&versions, "2", 10)),
        )));
        assert_eq!(app.succession.following.wanted(), None);

        // A check superseded by a fresh `Event::Serves` cannot overwrite it
        // with an older service run.
        app.succession.checking_service = Some(2);
        app.window_exit.update_prepared = true;
        drop(app.update_succession(Event::Serves(serving_version(&versions, "3", 20))));
        assert_eq!(app.succession.checking_service, None);
        assert_eq!(
            app.succession.following.wanted().map(|wanted| wanted.run),
            Some(20)
        );
        drop(app.update_succession(Event::CheckedService(
            2,
            Some(serving_version(&versions, "2", 10)),
        )));
        assert_eq!(
            app.succession.following.wanted().map(|wanted| wanted.run),
            Some(20)
        );
    }

    fn pending_reveal_pair(window: window::Id) -> (TakeoverReveal, Listener) {
        let (mine, host_end) = window_words::pair().unwrap();
        let (host, _) = window_words::on(mine).unwrap();
        let (_, listener) = window_words::on(host_end).unwrap();
        (
            TakeoverReveal {
                window,
                mode: window::Mode::Windowed,
                host,
                release_writes: None,
                activate_on_macos: false,
            },
            listener,
        )
    }

    #[test]
    fn takeover_reveal_waits_for_opening_panes_and_respects_deadline() {
        use iced::runtime::{Action, window::Action as WindowAction};

        // 1. When a visible pane is still loading, takeover stays withheld until
        //    it finishes, then reveals immediately on the first settled update.
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let main = window::Id::unique();
        app.core.set_main_window_id(Some(main));
        let card = app.workspace.focused().unwrap();
        let _ = app.workspace.resize_viewport(1200.0);
        app.cards.insert(card, CardRuntime::Loading);
        assert!(app.visible_panes_opening());

        let (reveal, mut host) = pending_reveal_pair(main);
        app.succession.pending_reveal = Some(reveal);
        let held = app.maybe_reveal_takeover();
        assert_eq!(held.units(), 0);
        assert!(app.succession.has_pending_reveal());
        assert_eq!(word(&mut host), None);

        // Once the pane has settled, reveal runs at once and requests set_mode.
        app.cards
            .insert(card, CardRuntime::Failed("settled".into()));
        assert!(!app.visible_panes_opening());
        let reveal_task = app.maybe_reveal_takeover();
        assert!(!app.succession.has_pending_reveal());
        let mut stream = iced::runtime::task::into_stream(reveal_task).expect("reveal task");
        let first = iced::futures::executor::block_on(stream.next());
        assert!(matches!(
            first,
            Some(Action::Window(WindowAction::SetMode(id, window::Mode::Windowed)))
                if id == main
        ));

        // Presenting that frame emits Word::Show to the host.
        iced::runtime::frame::presented(main);
        assert_eq!(word(&mut host), Some(Word::Show));

        // A late deadline after reveal is a no-op.
        let late = app.update_succession(Event::RevealDeadline);
        assert_eq!(late.units(), 0);

        // 2. If a visible pane stays loading past the deadline, RevealDeadline
        //    reveals anyway so takeover can never hang.
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let main = window::Id::unique();
        app.core.set_main_window_id(Some(main));
        let card = app.workspace.focused().unwrap();
        let _ = app.workspace.resize_viewport(1200.0);
        app.cards.insert(card, CardRuntime::Loading);
        assert!(app.visible_panes_opening());

        let (reveal, mut host) = pending_reveal_pair(main);
        app.succession.pending_reveal = Some(reveal);
        let deadline_task = app.update_succession(Event::RevealDeadline);
        assert!(!app.succession.has_pending_reveal());
        let mut stream = iced::runtime::task::into_stream(deadline_task).expect("deadline task");
        let first = iced::futures::executor::block_on(stream.next());
        assert!(matches!(
            first,
            Some(Action::Window(WindowAction::SetMode(id, window::Mode::Windowed)))
                if id == main
        ));
        iced::runtime::frame::presented(main);
        assert_eq!(word(&mut host), Some(Word::Show));
    }

    #[test]
    fn early_window_message_captures_compositor_and_lifecycle_events_during_preparing() {
        let id = window::Id::unique();
        assert!(matches!(
            early_window_message(
                &iced::Event::Window(window::Event::Opened {
                    position: Some(iced::Point::new(10.0, 20.0)),
                    size: iced::Size::new(1280.0, 800.0),
                }),
                id
            ),
            Some(Message::WindowOpened { window, .. }) if window == id
        ));
        assert!(matches!(
            early_window_message(
                &iced::Event::Window(window::Event::Resized(iced::Size::new(1600.0, 900.0))),
                id
            ),
            Some(Message::WindowResized { window, .. }) if window == id
        ));
        assert!(matches!(
            early_window_message(&iced::Event::Window(window::Event::Rescaled(1.5)), id),
            Some(Message::WindowScaleFactorChanged(window, scale))
                if window == id && (scale - 1.5).abs() < f32::EPSILON
        ));
        assert!(matches!(
            early_window_message(&iced::Event::Window(window::Event::Focused), id),
            Some(Message::RefreshUi(refresh_ui::Action::Focused(window, true))) if window == id
        ));
        assert!(matches!(
            early_window_message(&iced::Event::Window(window::Event::Occluded(true)), id),
            Some(Message::RefreshUi(refresh_ui::Action::Occluded(window, true))) if window == id
        ));
        assert!(matches!(
            early_window_message(&iced::Event::Window(window::Event::CloseRequested), id),
            Some(Message::WindowCloseRequested(window)) if window == id
        ));
        assert!(
            early_window_message(
                &iced::Event::Mouse(iced::mouse::Event::CursorMoved {
                    position: iced::Point::ORIGIN,
                }),
                id
            )
            .is_none()
        );
    }
}

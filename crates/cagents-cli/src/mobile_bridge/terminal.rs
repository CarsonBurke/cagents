//! A phone's view of a terminal agent's current screen, and what the phone
//! types into it.
//!
//! The phone watches one terminal at a time and types only into that one,
//! and only while the agent it opened still runs there: what it leaves behind
//! may be a shell, which the person didn't mean to type into.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant, UNIX_EPOCH},
};

use cagents_mobile_api as api;
use cagents_terminal_client::{HostedTerminalHandle, InputOutcome};
use crossbeam_channel::{
    Receiver, RecvError, RecvTimeoutError, Sender, TryRecvError, after, at, bounded, never,
    select_biased, unbounded,
};
use sha2::{Digest, Sha256};
use unicode_width::UnicodeWidthStr;

use cagents::{
    agent::Provider,
    control::ControlClient,
    digest,
    mobile::access::Claim,
    model::{HostSessionProof, TerminalId},
    terminal::{
        KeyAction, KeyInput, KeyModifiers, PasteOrigin, RenderSnapshot, RowSnapshot, TerminalEvent,
        TerminalKey, TerminalSendError, ipc::MAX_INPUT_BYTES,
    },
};

use super::{Outbox, PendingScreen, WatchSocket, terminal_history::History, translate};

pub(super) const OPEN_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_ROWS: usize = 128;
pub(super) const MAX_ROW_BYTES: usize = 2048;
const MAX_SCREEN_BYTES: usize = 32 * 1024;
/// The phone shows about ten screens a second. Its acknowledgement releases
/// the daemon's next capture, so acknowledging every frame as it arrives
/// would only make a busy terminal capture frames no one sees, and push them
/// to every other window showing it.
const ACKNOWLEDGEMENT_INTERVAL: Duration = Duration::from_millis(100);

/// How long a terminal's lost connection goes unmentioned. The daemon ends a
/// phone's connections together, and a terminal said to have ended isn't
/// followed again, so the phone should hear only that the bridge did.
const BRIDGE_ENDS: Duration = Duration::from_secs(1);

/// How many inputs may wait for the terminal to take the one before them.
const MAX_INPUTS: usize = 64;

/// How long Enter waits for the terminal to show what came of the text before
/// it. A program that draws nothing new is taken to ask nothing new.
const TEXT_SHOWS: Duration = Duration::from_millis(250);

pub(super) struct Watch {
    pub session: TerminalId,
    // Dropping the sender wakes the watch even when the terminal is quiet.
    _stop: Sender<()>,
    inputs: Sender<Typed>,
    lookup: WatchSocket,
    publisher: Publisher,
    /// What the phone asked to read above the screen, once it has.
    history: Option<History>,
    socket: PathBuf,
    proof: HostSessionProof,
    claim: Claim,
}

impl Watch {
    pub fn start(
        id: u64,
        session: TerminalId,
        socket: PathBuf,
        proof: HostSessionProof,
        claim: Claim,
        outbox: Outbox,
    ) -> std::io::Result<Self> {
        let (stop, stopped) = bounded(0);
        let (inputs, typed) = unbounded();
        let lookup = WatchSocket::default();
        let worker_lookup = lookup.clone();
        let publisher = Publisher {
            session,
            state: Arc::new(Mutex::new(Some(State::Opening(id)))),
            pending: PendingScreen::default(),
            outbox,
        };
        let worker = publisher.clone();
        let (daemon, host, phone) = (socket.clone(), proof.clone(), claim.clone());
        thread::Builder::new()
            .name("mobile-terminal".into())
            .spawn(move || {
                let provider = find_provider(&socket, &proof, session, &worker_lookup);
                worker_lookup.stop();
                let ending = match provider {
                    Ok(provider) => follow(&worker, stopped, typed, provider, socket, proof, claim),
                    Err(error) => Some(error),
                };
                if let Some(ending) = ending {
                    worker.finish(ending);
                }
            })?;
        Ok(Self {
            session,
            _stop: stop,
            inputs,
            lookup,
            publisher,
            history: None,
            socket: daemon,
            proof: host,
            claim: phone,
        })
    }

    /// Reads what the terminal printed above its screen for the phone's
    /// request `id`, which this answers: the page above `above`, as the one
    /// below it named that place, or the newest rows.
    pub fn read_history(&mut self, id: u64, above: Option<&str>) -> Result<(), api::Error> {
        let above = above.map(str::parse).transpose()?;
        // Until the first screen the terminal may not be an agent's at all.
        match *self.publisher.state.lock().unwrap() {
            Some(State::Open) => {}
            Some(State::Opening(_)) => {
                return Err(unavailable(
                    "The terminal is still opening. Try again in a moment.",
                ));
            }
            None => return Err(not_followed()),
        }
        let history = match &mut self.history {
            Some(history) => history,
            none => none.insert(
                History::start(
                    self.session,
                    self.socket.clone(),
                    self.proof.clone(),
                    self.claim.clone(),
                )
                .map_err(|error| unavailable(format!("Could not read the terminal: {error}")))?,
            ),
        };
        history.read(id, above, self.publisher.outbox.clone());
        Ok(())
    }

    /// Types `input` for the phone's request `id`, which this answers.
    pub fn input(&self, id: u64, input: Input) {
        let answer = Answer::new(id, self.publisher.outbox.clone());
        if self.inputs.len() >= MAX_INPUTS {
            answer.refuse(unavailable(
                "The terminal hasn't taken what you typed before this yet. Try again.",
            ));
            return;
        }
        // A watch that has ended drops what it is sent, which answers it. A
        // bounded channel would keep what waits in it until this one goes too.
        let _ = self.inputs.send(Typed { input, answer });
    }
}

/// Why the history of a terminal the phone doesn't follow isn't read.
pub(super) fn not_followed() -> api::Error {
    api::Error {
        open_url: None,
        code: api::ErrorCode::NotWatching,
        message: "Open the terminal before reading its earlier output.".into(),
    }
}

/// What a phone types, checked as far as it can be without the terminal. Its
/// `screen` is the [`api::TerminalScreen::number`] of the one the phone showed
/// then.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Input {
    Key {
        key: KeyInput,
        screen: u64,
    },
    Paste {
        text: String,
        submit: bool,
        screen: u64,
    },
    /// An answer to the question the phone shows, by [`api::TerminalPrompt`].
    Choose {
        prompt: String,
        number: u8,
    },
}

impl Input {
    pub fn key(
        key: api::TerminalKey,
        modifiers: KeyModifiers,
        screen: u64,
    ) -> Result<Self, api::Error> {
        let key = match key {
            api::TerminalKey::Enter => TerminalKey::Enter,
            api::TerminalKey::Escape => TerminalKey::Escape,
            api::TerminalKey::Tab => TerminalKey::Tab,
            api::TerminalKey::Backspace => TerminalKey::Backspace,
            api::TerminalKey::Delete => TerminalKey::Delete,
            api::TerminalKey::Up => TerminalKey::ArrowUp,
            api::TerminalKey::Down => TerminalKey::ArrowDown,
            api::TerminalKey::Left => TerminalKey::ArrowLeft,
            api::TerminalKey::Right => TerminalKey::ArrowRight,
            api::TerminalKey::Home => TerminalKey::Home,
            api::TerminalKey::End => TerminalKey::End,
            api::TerminalKey::PageUp => TerminalKey::PageUp,
            api::TerminalKey::PageDown => TerminalKey::PageDown,
            api::TerminalKey::Character(typed) if typed.is_control() => {
                return Err(super::bad_request(
                    "Name a control character by its key and modifiers.",
                ));
            }
            api::TerminalKey::Character(typed) => {
                return Ok(Self::Key {
                    key: character(typed, modifiers),
                    screen,
                });
            }
        };
        Ok(Self::Key {
            key: named(key, modifiers),
            screen,
        })
    }

    pub fn paste(mut text: String, submit: bool, screen: u64) -> Result<Self, api::Error> {
        // A program that doesn't mark pastes enters the line these end, which
        // is `submit`'s to ask for.
        text.truncate(text.trim_end_matches(['\n', '\r']).len());
        if text.is_empty() {
            return Err(super::bad_request("There is nothing to paste."));
        }
        if text.len() > MAX_INPUT_BYTES {
            return Err(super::bad_request(
                &TerminalSendError::PasteTooLarge(text.len()).to_string(),
            ));
        }
        Ok(Self::Paste {
            text,
            submit,
            screen,
        })
    }

    /// The screen it was typed on, if it could answer a question there. Escape
    /// and Ctrl+C only turn one down.
    fn may_answer_on(&self) -> Option<u64> {
        let ctrl = KeyModifiers {
            control: true,
            ..KeyModifiers::default()
        };
        match self {
            Self::Key { key, screen } => match key.key {
                TerminalKey::Escape => None,
                TerminalKey::Character('c') if key.modifiers == ctrl => None,
                _ => Some(*screen),
            },
            Self::Paste { screen, .. } => Some(*screen),
            // It names the question.
            Self::Choose { .. } => None,
        }
    }

    /// Gives it to `terminal`, whose agent is doing `activity` on `frame`. The
    /// phone was sent `shown`.
    fn give(
        self,
        terminal: &HostedTerminalHandle,
        frame: &RenderSnapshot,
        shown: &Shown,
        activity: api::Activity,
    ) -> Result<Typing, api::Error> {
        if let Some(screen) = self.may_answer_on()
            && Question::on(frame).is_some_and(|asked| !shown.asked(&asked, screen))
        {
            return Err(super::bad_request(
                "The terminal asks something new. Look at it before you type this.",
            ));
        }
        let (outcome, enter) = match self {
            Self::Key { key, .. } => (press(terminal, key)?, None),
            Self::Paste {
                text,
                submit,
                screen,
            } => {
                if !frame.scroll.bracketed_paste && text.contains(['\n', '\r']) {
                    return Err(super::bad_request(
                        "This program enters each line on its own. Send one line at a time.",
                    ));
                }
                let enter = submit.then(|| Enter {
                    text: text.clone(),
                    screen,
                });
                let outcome = terminal
                    .paste_once(text, PasteOrigin::Clipboard)
                    .map_err(refused)?;
                (outcome, enter)
            }
            Self::Choose {
                prompt: asked,
                number,
            } => {
                let shown = (activity == api::Activity::Waiting)
                    .then(|| Question::on(frame))
                    .flatten()
                    .map(|question| question.prompt)
                    .filter(|shown| shown.id == asked)
                    .ok_or_else(|| {
                        super::bad_request("The terminal no longer asks this. Look at it again.")
                    })?;
                let digit = shown
                    .choices
                    .iter()
                    .find(|choice| choice.number == number)
                    .and_then(|choice| char::from_digit(choice.number.into(), 10))
                    .ok_or_else(|| super::bad_request("The terminal doesn't offer that answer."))?;
                (
                    press(terminal, character(digit, KeyModifiers::default()))?,
                    None,
                )
            }
        };
        Ok(Typing::new(outcome, enter))
    }
}

/// A key that types no text.
fn named(key: TerminalKey, modifiers: KeyModifiers) -> KeyInput {
    KeyInput {
        action: KeyAction::Press,
        key,
        modifiers,
        text: None,
        unshifted_codepoint: None,
    }
}

/// A character's key as a phone presses it. A capital is its letter's key with
/// Shift, as on a keyboard.
fn character(character: char, mut modifiers: KeyModifiers) -> KeyInput {
    let mut lower = character.to_lowercase();
    let plain = match (lower.next(), lower.next()) {
        (Some(lower), None) => lower,
        _ => character,
    };
    modifiers.shift |= plain != character;
    KeyInput {
        action: KeyAction::Press,
        key: TerminalKey::Character(plain),
        modifiers,
        text: Some(character.to_string()),
        unshifted_codepoint: Some(plain),
    }
}

/// Presses `key` and lets it go at once. Only a program that asked to hear of
/// releases gets the second, which nobody waits for.
fn press(
    terminal: &HostedTerminalHandle,
    key: KeyInput,
) -> Result<Receiver<InputOutcome>, api::Error> {
    let release = KeyInput {
        action: KeyAction::Release,
        text: None,
        ..key.clone()
    };
    let outcome = terminal.key_once(key).map_err(refused)?;
    let _ = terminal.key_once(release);
    Ok(outcome)
}

fn refused(error: TerminalSendError) -> api::Error {
    match error {
        TerminalSendError::Closed => not_watching(),
        error => not_taken(error),
    }
}

fn not_taken(why: impl std::fmt::Display) -> api::Error {
    unavailable(format!("The terminal didn't take that: {why}"))
}

/// An [`Input`] on its way to the terminal.
struct Typed {
    input: Input,
    answer: Answer,
}

/// Answers the phone's request for an [`Input`] once, refusing it if it is
/// dropped on the way.
struct Answer {
    id: Option<u64>,
    outbox: Outbox,
    /// What to say when it is dropped.
    dropped: fn() -> api::Error,
}

impl Answer {
    fn new(id: u64, outbox: Outbox) -> Self {
        Self {
            id: Some(id),
            outbox,
            dropped: not_watching,
        }
    }

    /// Its input was given to the daemon, which may take it even if nothing is
    /// heard of it again.
    fn given(mut self) -> Self {
        self.dropped = unknown;
        self
    }

    fn ok(mut self) {
        if let Some(id) = self.id.take() {
            self.outbox.ok(id);
        }
    }

    fn refuse(mut self, error: api::Error) {
        if let Some(id) = self.id.take() {
            self.outbox.error(Some(id), error);
        }
    }
}

impl Drop for Answer {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.outbox.error(Some(id), (self.dropped)());
        }
    }
}

/// Enter, to press once the terminal took `text`, which was typed on `screen`.
struct Enter {
    text: String,
    screen: u64,
}

impl Enter {
    /// Whether `frame` asks something that wasn't on the screen the text was
    /// typed on, which Enter would answer. Unless the agent waits, that may be
    /// the text itself, which can look like a question once it shows.
    fn would_answer_another(
        &self,
        frame: &RenderSnapshot,
        shown: &Shown,
        activity: api::Activity,
    ) -> bool {
        Question::on(frame).is_some_and(|now| {
            !shown.asked(&now, self.screen)
                && (activity == api::Activity::Waiting || !now.is_in(&self.text))
        })
    }
}

/// How far the daemon is with an [`Input`].
enum Step {
    /// It has all of it.
    Whole,
    /// It has the text, and not yet Enter.
    Text(Enter),
    /// It took the text, whose Enter waits until `by` for the terminal to show
    /// what came of it: a frame later than the one it showed `then`, once
    /// that is known.
    Pasted {
        enter: Enter,
        then: Option<u64>,
        by: Instant,
    },
    /// It took the text, and has Enter.
    Entered,
}

/// An [`Input`] the daemon is taking. The next one waits for it, so that they
/// arrive in order and nothing comes between a text and its Enter.
struct Typing {
    step: Step,
    /// The daemon's answer to what it was last given.
    outcome: Receiver<InputOutcome>,
    /// Fires when [`Step::Pasted`] has waited long enough.
    due: Receiver<Instant>,
}

impl Typing {
    fn new(outcome: Receiver<InputOutcome>, enter: Option<Enter>) -> Self {
        Self {
            step: enter.map_or(Step::Whole, Step::Text),
            outcome,
            due: never(),
        }
    }

    /// What is left to do now that the daemon said `outcome`, or the
    /// connection was lost before it did.
    fn settle(self, outcome: Result<InputOutcome, RecvError>) -> Result<Option<Self>, api::Error> {
        let error = match (outcome, self.step) {
            (Ok(InputOutcome::Taken), Step::Text(enter)) => {
                let by = Instant::now() + TEXT_SHOWS;
                return Ok(Some(Self {
                    step: Step::Pasted {
                        enter,
                        then: None,
                        by,
                    },
                    outcome: never(),
                    due: at(by),
                }));
            }
            (Ok(InputOutcome::Taken), _) => return Ok(None),
            (outcome, step) => {
                let error = match outcome {
                    Ok(InputOutcome::Refused(why)) => not_taken(why),
                    Err(RecvError) => unknown(),
                    Ok(InputOutcome::Unsent | InputOutcome::Taken) => unavailable(
                        "The connection to the terminal was lost before this reached it.",
                    ),
                };
                match step {
                    Step::Entered => not_entered(error),
                    _ => error,
                }
            }
        };
        Err(error)
    }

    /// Presses the Enter that waits, once `frame` shows what came of its text
    /// or it has waited long enough.
    fn go_on(
        mut self,
        terminal: &HostedTerminalHandle,
        frame: &RenderSnapshot,
        shown: &Shown,
        activity: api::Activity,
    ) -> Result<Self, api::Error> {
        let Step::Pasted { enter, then, by } = &mut self.step else {
            return Ok(self);
        };
        if frame.generation <= *then.get_or_insert(frame.generation) && Instant::now() < *by {
            return Ok(self);
        }
        if enter.would_answer_another(frame, shown, activity) {
            return Err(not_entered(unavailable(
                "The terminal asks something new, which Enter would answer.",
            )));
        }
        let key = named(TerminalKey::Enter, KeyModifiers::default());
        Ok(Self {
            step: Step::Entered,
            outcome: press(terminal, key).map_err(not_entered)?,
            due: never(),
        })
    }
}

/// `error` came between a text and its Enter.
fn not_entered(mut error: api::Error) -> api::Error {
    let what = match error.code {
        api::ErrorCode::OutcomeUnknown => "may not be",
        _ => "isn't",
    };
    error.message = format!(
        "The text is in the terminal, but it {what} entered. {}",
        error.message
    );
    error
}

/// The watch ended before the daemon said what became of an input it was
/// given.
fn unknown() -> api::Error {
    api::Error {
        open_url: None,
        code: api::ErrorCode::OutcomeUnknown,
        message: "The connection to the terminal was lost as this was typed. Look at the terminal \
                  before you type it again."
            .into(),
    }
}

/// Why something typed into a terminal the phone doesn't follow went nowhere.
pub(super) fn not_watching() -> api::Error {
    api::Error {
        open_url: None,
        code: api::ErrorCode::NotWatching,
        message: "Open the terminal before typing into it.".into(),
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        // Fence any publisher that is still processing a wake, and answer an
        // open that was superseded before its first frame.
        let previous = self.publisher.state.lock().unwrap().take();
        self.lookup.stop();
        if let Some(State::Opening(id)) = previous {
            self.publisher.outbox.error(
                Some(id),
                api::Error {
                    open_url: None,
                    code: api::ErrorCode::Unavailable,
                    message: "The terminal was closed on the phone before it opened.".into(),
                },
            );
        }
    }
}

enum State {
    Opening(u64),
    Open,
}

#[derive(Clone)]
struct Publisher {
    session: TerminalId,
    state: Arc<Mutex<Option<State>>>,
    pending: PendingScreen,
    outbox: Outbox,
}

impl Publisher {
    fn screen(&self, screen: api::TerminalScreen) {
        let mut state = self.state.lock().unwrap();
        match *state {
            None => return,
            Some(State::Opening(id)) => {
                self.outbox.ok(id);
                *state = Some(State::Open);
            }
            Some(State::Open) => {}
        }
        self.outbox.terminal_screen(&self.pending, screen);
    }

    fn finish(&self, error: api::Error) {
        // Order a last event against an unwatch or a watch that replaces us.
        let mut state = self.state.lock().unwrap();
        match state.take() {
            None => {}
            Some(State::Opening(id)) => self.outbox.error(Some(id), error),
            Some(State::Open) => self
                .outbox
                .event(api::Event::TerminalEnded(api::TerminalEnded {
                    session: self.session.to_string(),
                    message: error.message,
                })),
        }
    }
}

/// How a followed terminal ends whose connection did, once it is known that
/// the bridge isn't ending with it. `None` when the phone let it go.
fn lost(stopped: &Receiver<()>, message: impl Into<String>) -> Option<api::Error> {
    match stopped.recv_timeout(BRIDGE_ENDS) {
        Err(RecvTimeoutError::Timeout) => Some(unavailable(message)),
        _ => None,
    }
}

pub(super) fn unavailable(message: impl Into<String>) -> api::Error {
    api::Error {
        open_url: None,
        code: api::ErrorCode::Unavailable,
        message: message.into(),
    }
}

pub(super) fn exited(exit_code: u32, signal: Option<&str>) -> api::Error {
    api::Error {
        open_url: None,
        code: api::ErrorCode::NotWatchable,
        message: if let Some(signal) = signal {
            format!("The terminal exited after receiving {signal}.")
        } else {
            format!("The terminal exited with status {exit_code}.")
        },
    }
}

fn find_provider(
    socket: &Path,
    proof: &HostSessionProof,
    session: TerminalId,
    lookup: &WatchSocket,
) -> Result<Provider, api::Error> {
    let failed = |error| unavailable(format!("Could not list terminal agents: {error}"));
    let mut control =
        ControlClient::connect_observing_socket(socket, |stream| lookup.register(stream))
            .map_err(failed)?;
    if control.proof() != proof {
        return Err(unavailable("The computer's cagents daemon was replaced."));
    }
    control
        .mobile_sessions()
        .map_err(failed)?
        .iter()
        .find(|member| member.session.id == session)
        .and_then(translate::terminal_provider)
        .ok_or_else(|| api::Error {
            open_url: None,
            code: api::ErrorCode::NotWatchable,
            message: "Only a listed, running terminal agent can be followed.".into(),
        })
}

fn follow(
    publisher: &Publisher,
    stopped: Receiver<()>,
    typed: Receiver<Typed>,
    provider: Provider,
    socket: PathBuf,
    proof: HostSessionProof,
    claim: Claim,
) -> Option<api::Error> {
    if matches!(stopped.try_recv(), Err(TryRecvError::Disconnected)) {
        return None;
    }
    let (wake, updates) = bounded(1);
    let handle =
        match HostedTerminalHandle::observe_at(socket, publisher.session, proof, claim, move |_| {
            let _ = wake.try_send(());
        }) {
            Ok(handle) => handle,
            Err(error) => {
                return Some(unavailable(format!(
                    "Could not follow the terminal: {error}"
                )));
            }
        };
    let mut deadline = after(OPEN_TIMEOUT);
    let mut previous = None;
    let mut last_generation = None;
    let mut acknowledgement = Acknowledgement::default();
    let mut shown = Shown::default();
    let mut typing: Option<(Typing, Answer)> = None;
    let (no_outcome, no_more, not_due) = (never(), never(), never());
    loop {
        let mut input = None;
        let mut outcome = None;
        let (said, enter_due, next) = match &typing {
            Some((typing, _)) => (&typing.outcome, &typing.due, &no_more),
            None => (&no_outcome, &not_due, &typed),
        };
        select_biased! {
            recv(stopped) -> _ => return None,
            recv(deadline) -> _ => return Some(unavailable("The computer did not open the terminal in time.")),
            recv(acknowledgement.due) -> _ => {}
            recv(updates) -> update => {
                if update.is_err() {
                    return lost(&stopped, "The connection to the terminal ended.");
                }
            }
            // The watch holds the sender for as long as it isn't stopped.
            // What the checks below say of the terminal applies to it too:
            // each return and `continue` drops it, which refuses it.
            recv(next) -> next => input = next.ok(),
            recv(said) -> said => outcome = Some(said),
            recv(enter_due) -> _ => {}
        }
        if let Some(outcome) = outcome
            && let Some((given, answer)) = typing.take()
        {
            match given.settle(outcome) {
                Ok(Some(given)) => typing = Some((given, answer)),
                Ok(None) => answer.ok(),
                Err(error) => answer.refuse(error),
            }
        }

        // The renderer also wakes for semantic events. Drain those so the
        // ordinary terminal client can keep receiving grid updates.
        for event in handle.events().try_iter() {
            match event {
                TerminalEvent::Exited {
                    exit_code, signal, ..
                }
                | TerminalEvent::Completed {
                    exit_code, signal, ..
                } => {
                    return Some(exited(exit_code, signal.as_deref()));
                }
                // A lost connection says so of a running agent too.
                TerminalEvent::AgentActivityChanged(activity)
                    if activity.is_none_or(|activity| activity.provider != provider)
                        && handle.has_current_attachment() =>
                {
                    return Some(unavailable("The terminal is no longer running this agent."));
                }
                _ => {}
            }
        }
        match handle.current_attachment() {
            Ok(Some(_)) => {}
            Ok(None) if previous.is_none() => continue,
            Ok(None) => return lost(&stopped, "The terminal connection ended."),
            Err(message) if previous.is_none() => return Some(unavailable(message)),
            Err(message) => return lost(&stopped, message),
        }

        // The directory's provider can disappear between listing and attach,
        // or a provider launched inside a shell can return to its prompt.
        let frame = handle.snapshot();
        if frame.detached || frame.generation == 0 {
            continue;
        }
        let Some(activity) = handle
            .agent_activity()
            .filter(|activity| activity.provider == provider)
        else {
            if !handle.has_current_attachment() {
                continue;
            }
            return Some(unavailable("The terminal is no longer running this agent."));
        };
        let activity = translate::activity(activity.state);
        // The phone has seen this agent's screen, so what it types is for it.
        if let Some(Typed { input, answer }) = input.filter(|_| previous.is_some()) {
            match input.give(&handle, &frame, &shown, activity) {
                Ok(given) => typing = Some((given, answer.given())),
                Err(error) => answer.refuse(error),
            }
        }
        if let Some((given, answer)) = typing.take() {
            match given.go_on(&handle, &frame, &shown, activity) {
                Ok(given) => typing = Some((given, answer)),
                Err(error) => answer.refuse(error),
            }
        }
        let last_output_at = handle
            .activity()
            .and_then(|output| output.last_output_at_unix_ms.try_into().ok());
        if let Some(generation) = acknowledgement.take_due(frame.generation, Instant::now()) {
            handle.acknowledge_redraw(generation);
        }
        if last_generation == Some(frame.generation)
            && previous
                .as_ref()
                .is_some_and(|screen: &api::TerminalScreen| {
                    screen.activity == activity && screen.last_output_at == last_output_at
                })
        {
            continue;
        }
        let mut screen = screen(publisher.session, &frame, activity, last_output_at);
        screen.number = Some(shown.number);
        last_generation = Some(frame.generation);
        if previous.as_ref() != Some(&screen) {
            screen.number = Some(shown.next(Question::on(&frame)));
            publisher.screen(screen.clone());
            previous = Some(screen);
            deadline = never();
        }
    }
}

/// What this watch sent the phone, for telling what it could show when
/// something was typed on it.
#[derive(Default)]
struct Shown {
    /// The latest screen's.
    number: u64,
    /// What it asks, as the first screen to ask it did, and that one's number.
    question: Option<(Question, u64)>,
}

impl Shown {
    /// The number of the next screen, which asks `question`. It is the time,
    /// so that a screen an earlier watch sent isn't taken for one of this.
    fn next(&mut self, question: Option<Question>) -> u64 {
        let now = UNIX_EPOCH.elapsed().unwrap_or_default().as_millis();
        self.number = u64::try_from(now).unwrap_or_default().max(self.number + 1);
        self.question = question.map(|now| match self.question.take() {
            Some((asked, since)) if asked.is(&now) => (asked, since),
            _ => (now, self.number),
        });
        self.number
    }

    /// Whether `question` is what the phone's `screen` asked, and every one
    /// since.
    fn asked(&self, question: &Question, screen: u64) -> bool {
        self.question.as_ref().is_some_and(|(asked, since)| {
            asked.is(question) && (*since..=self.number).contains(&screen)
        })
    }
}

/// Paces the phone's redraw acknowledgements to [`ACKNOWLEDGEMENT_INTERVAL`].
struct Acknowledgement {
    generation: u64,
    at: Option<Instant>,
    /// Fires when a held-back acknowledgement is due. Nothing else may wake
    /// the watch: until the phone acknowledges, the daemon sends no frame.
    due: Receiver<Instant>,
}

impl Default for Acknowledgement {
    fn default() -> Self {
        Self {
            generation: 0,
            at: None,
            due: never(),
        }
    }
}

impl Acknowledgement {
    /// The generation to acknowledge now that the phone shows `shown`, if
    /// any. A newer frame within the interval is acknowledged when it ends.
    fn take_due(&mut self, shown: u64, now: Instant) -> Option<u64> {
        if shown <= self.generation {
            return None;
        }
        let due = self.at.map_or(now, |at| at + ACKNOWLEDGEMENT_INTERVAL);
        if now < due {
            self.due = at(due);
            return None;
        }
        self.generation = shown;
        self.at = Some(now);
        self.due = never();
        Some(shown)
    }
}

/// A row's plain text in at most `limit` bytes, and whether it was cut to fit.
pub(super) fn row_text(row: &RowSnapshot, limit: usize) -> (String, bool) {
    // Work on cell text only: no terminal sequences, hyperlinks or styles
    // cross the bridge. Cap at a character boundary before allocating.
    let mut line = String::new();
    let mut covered_until = 0;
    let mut cut = false;
    'cells: for (column, cell) in row.cells.iter().enumerate() {
        if cell.text.is_empty() && column < covered_until {
            // The leading cell already accounted for this wide glyph.
            continue;
        }
        let text = if cell.style.invisible || cell.text.is_empty() {
            " "
        } else {
            cell.text.as_str()
        };
        for ch in text.chars().filter(|ch| !ch.is_control()) {
            if line.len() + ch.len_utf8() > limit {
                cut = true;
                break 'cells;
            }
            line.push(ch);
        }
        covered_until = column + text.width().max(1);
    }
    line.truncate(line.trim_end().len());
    (line, cut)
}

/// The rows of `frame` as plain text, and whether some didn't fit.
fn visible(frame: &RenderSnapshot) -> (Vec<String>, bool) {
    let mut lines = Vec::with_capacity(frame.lines.len().min(MAX_ROWS));
    let mut remaining = MAX_SCREEN_BYTES;
    let mut clipped = frame.lines.len() > MAX_ROWS;
    for row in frame.lines.iter().rev().take(MAX_ROWS) {
        let (line, cut) = row_text(row, remaining.min(MAX_ROW_BYTES));
        clipped |= cut;
        remaining -= line.len();
        lines.push(line);
        if remaining == 0 {
            clipped |= lines.len() < frame.lines.len();
            break;
        }
    }
    lines.reverse();
    (lines, clipped)
}

fn screen(
    session: TerminalId,
    frame: &RenderSnapshot,
    activity: api::Activity,
    last_output_at: Option<u64>,
) -> api::TerminalScreen {
    let (lines, clipped) = visible(frame);
    let prompt = (activity == api::Activity::Waiting)
        .then(|| Question::of(&lines, frame.columns))
        .flatten()
        .map(|question| question.prompt);
    api::TerminalScreen {
        session: session.to_string(),
        activity,
        last_output_at,
        columns: frame.columns,
        rows: frame.rows,
        lines,
        clipped,
        earlier: frame.scroll.scrollable(),
        number: None,
        prompt,
    }
}

/// The most answers a question on screen offers: each is chosen by one digit.
const MAX_CHOICES: usize = 9;

/// The question an agent waits on, as Claude Code and Codex draw one: answers
/// counting from 1, a pointer at one of them, maybe in a box. A list in the
/// agent's own words has no pointer, so it isn't taken for one.
struct Question {
    /// The rows above its answers.
    above: Vec<String>,
    prompt: api::TerminalPrompt,
}

impl Question {
    /// Whether this is `other`, drawn again. Its answers may have changed, as
    /// one does that is typed into, and pushed rows off the top.
    fn is(&self, other: &Self) -> bool {
        let (above, below) = (&self.above, &other.above);
        above == below
            || !above.is_empty()
                && !below.is_empty()
                && (above.ends_with(below) || below.ends_with(above))
    }

    /// Whether `text` lists these answers itself, and no others, so that this
    /// is only the text as the terminal shows it.
    fn is_in(&self, text: &str) -> bool {
        // The terminal breaks a long line where it likes.
        let bare = |label: &str| label.split_whitespace().collect::<String>();
        let listed = text
            .lines()
            .filter_map(|line| numbered(line.trim_start()))
            .map(|(number, label)| (number, bare(label)));
        let offered = self
            .prompt
            .choices
            .iter()
            .map(|choice| (usize::from(choice.number), bare(&choice.label)));
        listed.eq(offered)
    }

    fn on(frame: &RenderSnapshot) -> Option<Self> {
        Self::of(&visible(frame).0, frame.columns)
    }

    fn of(lines: &[String], columns: u16) -> Option<Self> {
        let mut found: Vec<String> = Vec::new();
        let mut pointed = false;
        // The columns left beside a label whose words may go on in the next row.
        let mut room = None;
        // The rows without their box and pointer, and where in them the list is.
        let mut texts: Vec<&str> = Vec::with_capacity(lines.len());
        let (mut start, mut end) = (0, 0);
        for line in lines {
            let line = line.trim_end();
            let (content, limit) = match line.strip_suffix('│') {
                Some(content) => (content.trim_end(), content.width()),
                None => (line, usize::from(columns)),
            };
            let left = limit.saturating_sub(content.width());
            let text = content.trim_start().trim_start_matches('│').trim_start();
            let (pointer, text) = match text.strip_prefix(['❯', '›', '>']) {
                Some(text) => (true, text.trim_start()),
                None => (false, text),
            };
            texts.push(text);
            if is_rule(line) {
                room = None;
                continue;
            }
            if let Some((number, label)) = numbered(text) {
                if number == 1 {
                    found.clear();
                    pointed = false;
                    start = texts.len() - 1;
                }
                if number == found.len() + 1 {
                    pointed |= pointer;
                    found.push(label.to_owned());
                    end = texts.len();
                    room = Some(left);
                    continue;
                }
            }
            // A row that had room for the next word ended where it meant to, and
            // what follows describes the entry rather than finishing its name.
            let word = text.split_whitespace().next().map(UnicodeWidthStr::width);
            room = match (room, word, found.last_mut()) {
                (Some(room), Some(word), Some(label)) if room <= word + WRAP_MARGIN => {
                    label.push(' ');
                    label.push_str(text);
                    end = texts.len();
                    Some(left)
                }
                _ => None,
            };
        }
        if !pointed || !(2..=MAX_CHOICES).contains(&found.len()) {
            return None;
        }
        // What it asks about is above its answers, such as a change to a file or
        // the lines of a command, and rules can divide that. So it is all that
        // shows above them: an answer is refused rather than given to another
        // question. Moving the pointer makes no difference.
        let mut question = Sha256::new();
        for text in &texts[..end] {
            question.update(text);
            question.update("\n");
        }
        Some(Self {
            above: texts[..start]
                .iter()
                .map(|text| (*text).to_owned())
                .collect(),
            prompt: api::TerminalPrompt {
                id: digest::hex(&question.finalize()[..8]),
                choices: (1..)
                    .zip(found)
                    .map(|(number, label)| api::TerminalChoice { number, label })
                    .collect(),
            },
        })
    }
}

/// Whether `line` only draws: the edge of a box, or a rule across the screen.
fn is_rule(line: &str) -> bool {
    let line = line.trim();
    !line.is_empty() && line.chars().all(|c| ('\u{2500}'..='\u{257f}').contains(&c))
}

/// How many columns programs leave empty at the edge they wrap at, and the
/// space before the word that didn't fit.
const WRAP_MARGIN: usize = 4;

/// `2. Label` or `2) Label`, as its number and its label.
fn numbered(text: &str) -> Option<(usize, &str)> {
    let digits = text.len() - text.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let (number, rest) = text.split_at(digits);
    let label = rest.strip_prefix(['.', ')'])?.strip_prefix(' ')?.trim();
    (!label.is_empty()).then_some((number.parse().ok()?, label))
}

#[cfg(test)]
#[path = "terminal_tests.rs"]
pub(super) mod tests;

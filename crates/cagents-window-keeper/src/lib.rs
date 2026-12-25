//! Keeps a window while the program behind it is replaced, or has crashed.
//!
//! The keeper is the process the desktop started. It holds the connection to the compositor
//! and the window; the program that draws is its child, connected to the keeper instead. A
//! new version is started beside the old one, draws where nobody sees it, and gets the
//! window with its picture ready. To the compositor nothing has happened: same window, same
//! place, same focus.
//!
//! - `protocol`: what Wayland's messages look like (generated).
//! - `wire`: messages as bytes and descriptors.
//! - `proxy`: whose object is whose, and how the window changes hands.
//! - `devices`, `clipboard`: what a new owner has to be told, and what is answered for an
//!   old one.
//! - `course`: which program has the window and what happens next.
//! - `words`: what keeper and programs say to each other.
//! - `process`: programs as processes.
#![cfg(target_os = "linux")]

use std::{
    borrow::Cow,
    cell::Cell,
    collections::{BTreeMap, VecDeque},
    env,
    ffi::OsString,
    io,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

use cagents_os::window_words::{AFTER_CRASH, TRIED};
use serde_json::{Value, json};

mod clipboard;
mod course;
mod devices;
mod process;
#[rustfmt::skip]
mod protocol;
mod proxy;
mod sync;
#[cfg(test)]
mod tests;
mod wire;
mod words;

use course::{Course, Do, Id, Sight, Start};
use process::{Program, Signals};
use proxy::{Proxy, log};

/// Set for a program that is to connect to the display by itself.
pub const NO_KEEPER: &str = "CAGENTS_NO_KEEPER";

/// A program that was told to end has this long.
const TO_END: Duration = Duration::from_secs(2);
/// One that is told to by a signal may first ask someone something.
const TO_END_ASKED: Duration = Duration::from_secs(20);
/// How many words of a program are heard before everybody else has their turn.
const WORDS_AT_ONCE: usize = 256;
/// How long a compositor that went away is looked for.
const TO_RECONNECT: Duration = Duration::from_secs(5);

/// Runs a program with a window that outlives it. Returns the status to end with, or an error
/// when there never was a window; the program can then run without a keeper.
///
/// `once` names variables that tell of this one start, so only the first program gets them,
/// as it does the descriptors this process was started with. `instead` knows what to start in
/// place of a program that isn't there any more: a window can be older than its version's
/// folder.
///
/// # Safety
///
/// This process has no other thread.
pub unsafe fn run(
    program: OsString,
    arguments: Vec<OsString>,
    once: &[&str],
    instead: fn(&Path) -> Option<PathBuf>,
) -> io::Result<i32> {
    let start = first(program, arguments);
    let inherited = process::inherited();
    let display = connect()?;
    let signals = Signals::new()?;
    step_aside_on_panic(start.clone());
    let mut keeper = Keeper {
        proxy: Proxy::new(display)?,
        course: Course::default(),
        programs: BTreeMap::new(),
        signals,
        instead,
        left: Vec::new(),
        started: 0,
        asked_to_end: false,
        more: false,
    };
    let todo = keeper.course.begin(start);
    let mut end = keeper.carry_out(todo);
    if end.is_none() {
        // SAFETY: the caller promises that nobody else reads the environment, and nothing
        // here has opened what was there before it.
        unsafe { process::forget_the_start(once, inherited) };
    }
    while end.is_none() {
        end = keeper.turn();
    }
    keeper.finish();
    Ok(match end {
        Some(End::Status(status)) => status,
        Some(End::StepAside(start)) => {
            let error = process::become_program(&there(&start, instead));
            log(format_args!("the program can't be started: {error}"));
            1
        }
        None => 0,
    })
}

/// Becomes the program itself, connected to the display directly.
pub fn step_aside(program: OsString, arguments: Vec<OsString>) -> io::Error {
    process::become_program(&first(program, arguments))
}

fn first(program: OsString, arguments: Vec<OsString>) -> Start {
    Start {
        program,
        arguments,
        tried: env::var(TRIED).ok(),
        crashed: env::var(AFTER_CRASH).ok(),
    }
}

/// The same, or with the program that takes the place of one that is gone.
fn there(start: &Start, instead: fn(&Path) -> Option<PathBuf>) -> Cow<'_, Start> {
    let program = Path::new(&start.program);
    // One without a folder is looked for by whoever starts it.
    let gone = program.is_absolute() && matches!(program.try_exists(), Ok(false));
    match gone.then(|| instead(program)).flatten() {
        Some(program) => Cow::Owned(Start {
            program: program.into(),
            ..start.clone()
        }),
        None => Cow::Borrowed(start),
    }
}

/// The compositor, found the way every program does.
fn connect() -> io::Result<UnixStream> {
    let name = env::var_os("WAYLAND_DISPLAY")
        .filter(|name| !name.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no Wayland display"))?;
    let path = if name.is_absolute() {
        name
    } else {
        PathBuf::from(env::var_os("XDG_RUNTIME_DIR").unwrap_or_default()).join(name)
    };
    UnixStream::connect(path)
}

enum End {
    Status(i32),
    StepAside(Start),
}

struct Running {
    program: Program,
    /// Its number on the display's side, and whether it's still connected there.
    client: u32,
    connected: bool,
    /// It has said something, so it listens too.
    speaks: bool,
    /// It has said that it closes the window, and may have something to write.
    closing: bool,
    /// It's killed if it's still there then.
    until: Until,
}

/// How long a program has, for each reason it has to end.
#[derive(Default)]
struct Until {
    /// It was told to.
    told: Option<Instant>,
    /// It has left the display.
    left: Option<Instant>,
    /// It has taken its window away and still hasn't got another one.
    apart: Option<Instant>,
}

impl Until {
    fn first(&self) -> Option<Instant> {
        [self.told, self.left, self.apart]
            .into_iter()
            .flatten()
            .min()
    }

    /// It has left the display, and nobody draws the window it had if `stands`.
    fn leaves(&mut self, now: Instant, stands: bool, closing: bool) {
        // Such a window is there to be seen; a program that was told to leave, or whose window
        // is gone, may still have something to write.
        let writes = !stands || closing || self.told.is_some();
        self.left = Some(now + if writes { TO_END_ASKED } else { TO_END });
    }

    /// It says that it closes its window. Said on another connection, that may come after it
    /// has left. What it was told isn't changed by it.
    fn closes(&mut self, now: Instant) {
        if let Some(left) = &mut self.left {
            *left = now + TO_END_ASKED;
        }
    }
}

impl Running {
    fn deadline(&self) -> Option<Instant> {
        self.until.first()
    }

    fn end_if_late(&mut self, now: Instant) {
        if self.deadline().is_some_and(|until| now >= until) {
            self.program.kill();
            self.until = Until {
                told: Some(now + TO_END),
                ..Until::default()
            };
        }
    }
}

struct Keeper {
    proxy: Proxy,
    course: Course,
    programs: BTreeMap<Id, Running>,
    signals: Signals,
    /// See [`run`].
    instead: fn(&Path) -> Option<PathBuf>,
    /// Descriptors the old program left for the new one.
    left: Vec<OwnedFd>,
    started: Id,
    asked_to_end: bool,
    /// Not every word that was said has been heard.
    more: bool,
}

/// The compositor's side as the decisions see it.
struct Seen<'a>(&'a Proxy, &'a BTreeMap<Id, Running>);

impl Sight for Seen<'_> {
    fn quiet(&self) -> bool {
        self.0.quiet()
    }

    fn pictures(&self, id: Id) -> u32 {
        let running = self.1.get(&id);
        running.map_or(0, |running| self.0.pictures(running.client))
    }

    fn stands(&self) -> bool {
        self.0.stands()
    }
}

impl Keeper {
    fn turn(&mut self) -> Option<End> {
        self.wait();
        self.more = false;
        while let Some(signal) = self.signals.next() {
            if signal != libc::SIGINT {
                self.asked_to_end = true;
                let until = Instant::now() + TO_END_ASKED;
                for running in self.programs.values_mut() {
                    // A session that ends signals everyone itself, and a second signal means
                    // that saving takes too long. A word can't be mistaken for one.
                    if running.speaks && !running.program.words.ended() {
                        let leave = json!({ "leave": true });
                        running.program.words.say(&leave, Vec::new());
                    } else {
                        running.program.signal(signal);
                    }
                    running.until.told.get_or_insert(until);
                }
            }
        }
        if self.asked_to_end && self.programs.is_empty() {
            return Some(End::Status(0));
        }
        // First the display: how it stands decides what a program's end means.
        let left = match self.proxy.turn() {
            Ok(left) => left,
            Err(error) => {
                log(format_args!("{error}"));
                return self.reconnect();
            }
        };
        let now = Instant::now();
        let (stands, falls_apart) = (self.proxy.stands(), self.proxy.falls_apart());
        for running in self.programs.values_mut() {
            if left.contains(&running.client) {
                running.connected = false;
                running.until.leaves(now, stands, running.closing);
            }
            // It may still make itself a new one.
            let apart = running.connected && falls_apart == Some(running.client);
            let since = running.until.apart.unwrap_or(now + TO_END_ASKED);
            running.until.apart = apart.then_some(since);
        }
        for id in self.programs.keys().copied().collect::<Vec<_>>() {
            if let Some(end) = self.hear(id) {
                return Some(end);
            }
            let Some(running) = self.programs.get_mut(&id) else {
                continue;
            };
            let now = Instant::now();
            if let Some(how) = running.program.ended() {
                // It may have said why since.
                if let Some(end) = self.hear(id) {
                    return Some(end);
                }
                // Its last messages may have come after the look at the display above.
                if let Some(running) = self.programs.remove(&id) {
                    self.proxy.leave(running.client);
                }
                let seen = Seen(&self.proxy, &self.programs);
                let todo = self.course.ended(id, how, &seen, now);
                if self.asked_to_end && self.programs.is_empty() {
                    return Some(End::Status(how.status));
                }
                if let Some(end) = self.carry_out(todo) {
                    return Some(end);
                }
            } else {
                running.end_if_late(now);
            }
        }
        let seen = Seen(&self.proxy, &self.programs);
        let todo = self.course.turn(&seen, Instant::now());
        self.carry_out(todo)
    }

    /// What a program has said since.
    fn hear(&mut self, id: Id) -> Option<End> {
        for heard in 0.. {
            let running = self.programs.get_mut(&id)?;
            running.program.words.flush();
            if heard == WORDS_AT_ONCE {
                self.more = true;
                break;
            }
            let (word, fds) = running.program.words.hear()?;
            let closing = word.get("closing") == Some(&Value::Bool(true));
            if closing || !running.speaks {
                self.proxy.says_when(running.client, closing);
            }
            running.speaks = true;
            running.closing |= closing;
            if closing {
                running.until.closes(Instant::now());
            }
            let todo = self.course.said(id, &word, Instant::now());
            // They belong to this word only if someone is told of it.
            if todo.iter().any(|next| matches!(next, Do::Pass(..))) {
                self.left = fds;
            }
            if word.contains_key("window") {
                self.remember();
            }
            if let Some(end) = self.carry_out(todo) {
                return Some(end);
            }
        }
        None
    }

    fn wait(&self) {
        let mut on = vec![(self.signals.as_raw_fd(), true, false)];
        self.proxy.waits_for(&mut on);
        for running in self.programs.values() {
            let words = &running.program.words;
            // The end of the words is no news twice; the process says when it's over.
            if !words.ended() {
                on.push((words.as_raw_fd(), true, words.has_more_to_say()));
            }
            on.push((running.program.end_fd(), true, false));
        }
        let now = Instant::now();
        let times = [
            self.course.next_turn(),
            self.proxy.paces().then(|| now + proxy::PACE),
        ];
        let ends = self.programs.values().filter_map(Running::deadline);
        let more = (self.more || self.proxy.has_more()).then_some(now);
        let next = times.into_iter().flatten().chain(ends).chain(more).min();
        process::wait(&on, next.map(|next| next.saturating_duration_since(now)));
    }

    fn carry_out(&mut self, todo: Vec<Do>) -> Option<End> {
        let mut todo = VecDeque::from(todo);
        while let Some(next) = todo.pop_front() {
            match next {
                // Everybody was asked to end, and nobody comes after them.
                Do::Start(_) if self.asked_to_end => {
                    self.course.not_started();
                    if self.programs.is_empty() {
                        return Some(End::Status(0));
                    }
                }
                Do::Start(start) => {
                    todo.extend(match self.start(&start) {
                        Ok(id) => self.course.started(id, Instant::now()),
                        Err(error) => {
                            log(format_args!("{}: {error}", start.program.display()));
                            self.course.not_started()
                        }
                    });
                }
                Do::Say(id, word) => self.say(id, &word, Vec::new()),
                Do::Pass(id, mut word) => {
                    let left = std::mem::take(&mut self.left);
                    if !left.is_empty() {
                        word["descriptors"] = left.len().into();
                    }
                    self.say(id, &word, left);
                }
                Do::Kill(id) => {
                    if let Some(running) = self.programs.get_mut(&id) {
                        running.program.kill();
                    }
                }
                Do::Hold => self.proxy.hold(),
                Do::LetThrough => {
                    if let Err(error) = self.proxy.let_through() {
                        log(format_args!("{error}"));
                    }
                }
                Do::Show(id) => {
                    let running = self.programs.get(&id).filter(|running| running.connected);
                    match running.map(|running| self.proxy.show(running.client)) {
                        Some(Ok(took)) => {
                            let word = json!({ "shown": { "us": took.as_micros() as u64 } });
                            self.say(id, &word, Vec::new());
                            self.remember();
                        }
                        Some(Err(error)) => {
                            log(format_args!("{error}"));
                            return self.reconnect();
                        }
                        // It ends just now, and is started again then.
                        None => {}
                    }
                }
                Do::End(status) => return Some(End::Status(status)),
                Do::StepAside(start) => return Some(End::StepAside(start)),
            }
        }
        None
    }

    fn start(&mut self, start: &Start) -> io::Result<Id> {
        let (program, display) = Program::start(&there(start, self.instead))?;
        self.started += 1;
        if let Ok(mut pids) = LAST_RESORT.pids.try_lock() {
            pids.push(program.pid());
        }
        let client = self.proxy.add(display)?;
        self.programs.insert(
            self.started,
            Running {
                program,
                client,
                connected: true,
                speaks: false,
                closing: false,
                until: Until::default(),
            },
        );
        Ok(self.started)
    }

    fn say(&mut self, id: Id, word: &Value, fds: Vec<OwnedFd>) {
        if let Some(running) = self.programs.get_mut(&id) {
            if word.get("end").is_some() {
                running.until.told = Some(Instant::now() + TO_END);
            }
            running.program.words.say(word, fds);
        }
    }

    fn remember(&self) {
        if let (Some(start), Ok(mut last)) = (self.course.again(), LAST_RESORT.start.try_lock()) {
            *last = Some(start.clone());
        }
    }

    /// The compositor is gone or has refused something: every window of this connection is
    /// gone too. A new connection and a new window, if there is still someone to connect to.
    fn reconnect(&mut self) -> Option<End> {
        // They see the end of their connection and save what they owe.
        for running in self.programs.values_mut() {
            running.connected = false;
            self.proxy.leave(running.client);
        }
        let begun = Instant::now();
        let display = loop {
            match connect() {
                Ok(display) => break display,
                Err(_) if begun.elapsed() < TO_RECONNECT && !self.asked_to_end => {
                    thread::sleep(Duration::from_millis(100));
                }
                Err(error) => {
                    log(format_args!("no display any more: {error}"));
                    return Some(End::Status(1));
                }
            }
        };
        self.proxy = match Proxy::new(display) {
            Ok(proxy) => proxy,
            Err(_) => return Some(End::Status(1)),
        };
        // Nobody opens the same window before that is done.
        self.finish();
        let todo = self.course.lost(Instant::now());
        self.carry_out(todo)
    }

    /// Waits until every program has ended, and kills those that take too long.
    fn wait_for_all(&mut self) {
        loop {
            let now = Instant::now();
            self.programs
                .retain(|_, running| running.program.ended().is_none());
            let Some(next) = self.programs.values().filter_map(Running::deadline).min() else {
                return;
            };
            for running in self.programs.values_mut() {
                running.end_if_late(now);
            }
            let on: Vec<_> = self
                .programs
                .values()
                .map(|running| (running.program.end_fd(), true, false))
                .collect();
            process::wait(&on, Some(next.saturating_duration_since(now)));
        }
    }

    /// Nobody is left behind.
    fn finish(&mut self) {
        let until = Instant::now() + TO_END;
        for running in self.programs.values_mut() {
            if running.until.left.is_none() {
                running.until.told.get_or_insert(until);
            }
        }
        self.wait_for_all();
    }
}

/// What is known when the keeper itself fails.
struct LastResort {
    start: Mutex<Option<Start>>,
    pids: Mutex<Vec<u32>>,
}

static LAST_RESORT: LastResort = LastResort {
    start: Mutex::new(None),
    pids: Mutex::new(Vec::new()),
};

/// A mistake in here must not cost anybody a window: the program goes on without a keeper.
fn step_aside_on_panic(start: Start) {
    thread_local!(static AGAIN: Cell<bool> = const { Cell::new(false) });
    *LAST_RESORT.start.lock().expect("nobody else is here yet") = Some(start);
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        report(panic);
        if AGAIN.replace(true) {
            return;
        }
        if let Ok(mut pids) = LAST_RESORT.pids.try_lock() {
            pids.drain(..).for_each(process::end_now);
        }
        if let Ok(start) = LAST_RESORT.start.try_lock()
            && let Some(start) = start.as_ref()
        {
            let error = process::become_program(start);
            log(format_args!("the program can't be started: {error}"));
        }
    }));
}

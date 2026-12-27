//! The host of a window that has no keeper: a thread in the window's own
//! process, and for the first moments of the next program, when the window's
//! process has ended, a small one of its own ([`watch`]).

use std::{
    collections::VecDeque,
    io,
    os::{
        fd::{AsFd as _, OwnedFd},
        unix::net::UnixStream,
    },
    process::{Child, Command, ExitStatus},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use crate::{
    pinned_process::PinnedProcess,
    window_words::{self, AFTER_CRASH, Heard, Listener, Program, Speaker, TRIED, Word},
};
use swap::{Act, Event, Outcome, Swap};

mod swap;

/// How soon a hand that lets go of the old window is noticed.
const HANDS: Duration = Duration::from_millis(20);
/// How long a new program that was handed the window before its first picture
/// may take to show it before the watcher stops waiting.
const OPENS: Duration = Duration::from_secs(60);
/// How long a new program that ends unasked is still taken for a bad one.
const SETTLE: Duration = Duration::from_secs(10);
/// How long a program may take to end once it has stopped speaking.
const ENDS: Duration = Duration::from_secs(1);
/// Set for a watcher that starts before the new program's first picture, so
/// [`SETTLE`] counts from [`Word::Show`] rather than from the hand-over.
const UNSHOWN: &str = "CAGENTS_WINDOW_UNSHOWN";

/// A window's own host.
pub struct OwnHost(JoinHandle<()>);

/// Starts the host of this process's window. `watcher` is the program that
/// calls [`watch`], `hands` whether the person drags, presses or composes
/// something in the window, which a keeper sees for itself, and `watched_by`
/// the watcher of this process itself, which has to hear [`Word::Closing`] if
/// this host ends the process. The socket is the window's end of the words.
pub fn start(
    watcher: Program,
    hands: Arc<AtomicBool>,
    watched_by: Option<Speaker>,
) -> io::Result<(UnixStream, OwnHost)> {
    let (window, host) = window_words::pair()?;
    let (speaker, listener) = window_words::on(host)?;
    let (say, said) = channel();
    let mut host = Host {
        swap: Swap::default(),
        old: speaker,
        new: None,
        attempt: 0,
        started: Instant::now(),
        let_go: None,
        watcher,
        watched_by,
        follows: None,
        hands,
        say: say.clone(),
        pending: VecDeque::new(),
    };
    let _ = listen(listener, say, None, None)?;
    let thread = std::thread::Builder::new()
        .name("window-host".into())
        .spawn(move || host.run(&said))?;
    Ok((window, OwnHost(thread)))
}

impl OwnHost {
    /// Waits until a program that was started for the window has ended or has
    /// it. The window has hung up before.
    pub fn wait(self) {
        let _ = self.0.join();
    }
}

/// Starts `again` should the program at the other end of `words` crash in its
/// first moments. One that says it closes is as good as one that lives on.
/// `tried` is what this process was told, see [`TRIED`].
pub fn watch(words: UnixStream, again: &Program, tried: Option<u32>) {
    let shown = std::env::var_os(UNSHOWN).is_none();
    watch_for(words, again, tried, shown, OPENS, SETTLE);
}

fn watch_for(
    words: UnixStream,
    again: &Program,
    tried: Option<u32>,
    mut shown: bool,
    opens: Duration,
    settle: Duration,
) {
    let mut until = Instant::now() + if shown { settle } else { opens };
    let Ok((_speaker, mut listener)) = window_words::on(words) else {
        return;
    };
    loop {
        match listener.hear(Some(until)) {
            Heard::Word(Word::Show, _) => {
                shown = true;
                until = Instant::now() + settle;
            }
            Heard::Word(Word::Closing, _) | Heard::Nothing => return,
            Heard::Word(..) => {}
            Heard::End => break,
        }
    }
    let crashed = if shown {
        "its window ended right after it opened"
    } else {
        "its window ended before its first picture"
    };
    match start_again(again, tried, Some(crashed)) {
        Ok(()) => tracing::warn!("a window's new program ended at once, so the one before it runs"),
        Err(error) => tracing::error!(%error, "could not start a window's program again"),
    }
}

/// Starts `program` for a window that no program has any more. It doesn't try
/// to follow the service's run `tried` once more, see [`TRIED`]. `crashed` is
/// how the program ended that should have had the window.
pub fn start_again(program: &Program, tried: Option<u32>, crashed: Option<&str>) -> io::Result<()> {
    let mut command = crate::control::window_program(program);
    command.env_remove(UNSHOWN);
    tell_tried(&mut command, tried);
    if let Some(crashed) = crashed {
        command.env(AFTER_CRASH, crashed);
    }
    command.spawn().map(drop)
}

fn tell_tried(command: &mut Command, run: Option<u32>) {
    if let Some(run) = run {
        command.env(TRIED, run.to_string());
    }
}

/// Something heard, from the old program or from the new one of an attempt.
struct Said {
    attempt: Option<u64>,
    /// Nothing once that end is gone.
    word: Option<Word>,
}

/// Hands on what `listener` hears, up to a new program's first picture:
/// whatever that says afterwards is for its watcher. When `stop` is given,
/// closing its write end ends this thread without reading more bytes out of
/// the socket.
fn listen(
    mut listener: Listener,
    say: Sender<Said>,
    attempt: Option<u64>,
    stop: Option<OwnedFd>,
) -> io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("window-words".into())
        .spawn(move || {
            loop {
                let heard = match &stop {
                    Some(stop) => listener.hear_until_stopped(stop.as_fd(), None),
                    None => listener.hear(None),
                };
                let word = match heard {
                    // Nothing but facts goes from window to window here: both
                    // programs open their own devices and helpers.
                    Heard::Word(word, _) => Some(word),
                    Heard::Nothing if stop.is_some() => return,
                    Heard::Nothing => continue,
                    Heard::End => None,
                };
                let last = matches!(word, None | Some(Word::Show));
                // Its watcher hears what is still in the socket, but not what
                // was read along with its last word.
                if last && word.is_some() {
                    while let Heard::Word(word, _) = listener.hear(Some(Instant::now())) {
                        let word = Some(word);
                        let _ = say.send(Said { attempt, word });
                    }
                }
                if say.send(Said { attempt, word }).is_err() || last {
                    return;
                }
            }
        })
}

struct New {
    child: Child,
    speaker: Speaker,
    stop: Option<OwnedFd>,
    listening: Option<JoinHandle<()>>,
}

struct Host {
    swap: Swap,
    old: Speaker,
    new: Option<New>,
    attempt: u64,
    /// The new program, and since when the window stands still for it.
    started: Instant,
    let_go: Option<Instant>,
    watcher: Program,
    /// Whoever sees to this process itself, while it is still new.
    watched_by: Option<Speaker>,
    /// See [`window_words::Window::follows`].
    follows: Option<u32>,
    hands: Arc<AtomicBool>,
    say: Sender<Said>,
    pending: VecDeque<Said>,
}

impl Host {
    fn run(&mut self, said: &Receiver<Said>) {
        let mut old_ended = false;
        while !(old_ended && self.swap.idle()) {
            let event = match self.next(said) {
                Ok(said) => match (said.attempt, said.word) {
                    (None, Some(Word::Window(window))) => {
                        self.follows = window.follows;
                        continue;
                    }
                    (None, Some(word)) => Event::Old(word),
                    (None, None) => {
                        old_ended = true;
                        Event::OldEnded
                    }
                    // What is left to read of a program that was given up.
                    (Some(attempt), _) if attempt != self.attempt => continue,
                    (Some(_), Some(word)) => Event::New(word),
                    (Some(_), None) => Event::NewEnded,
                },
                Err(RecvTimeoutError::Timeout) => Event::Time,
                // The host itself holds a sender.
                Err(RecvTimeoutError::Disconnected) => return,
            };
            self.act(event, said);
        }
    }

    fn next(&mut self, said: &Receiver<Said>) -> Result<Said, RecvTimeoutError> {
        if let Some(item) = self.pending.pop_front() {
            return Ok(item);
        }
        let now = Instant::now();
        let look = if self.swap.waits_for_hands() {
            Some(now + HANDS)
        } else {
            self.swap.next_look()
        };
        match look {
            Some(at) => said.recv_timeout(at.saturating_duration_since(now)),
            None => said.recv().map_err(|_| RecvTimeoutError::Disconnected),
        }
    }

    fn act(&mut self, event: Event, said: &Receiver<Said>) {
        let ended = event == Event::NewEnded;
        let acts = self
            .swap
            .happened(event, self.hands.load(Ordering::Relaxed), Instant::now());
        let replaced = acts.contains(&Act::Over(Outcome::Replaced));
        let mut status: Option<ExitStatus> = None;
        for act in acts {
            match act {
                // One that ended by itself is the only one that can say how.
                Act::TellOld(Word::Stay(ask, Some(why))) if ended => {
                    let crashed = match status {
                        Some(status) if status.success() => None,
                        Some(status) => Some(format!("{why} ({status})")),
                        None => Some(why),
                    };
                    tell(&self.old, Word::Stay(ask, crashed));
                }
                Act::Start(program) => self.start(&program),
                Act::TellOld(word) => {
                    match word {
                        Word::LetGo(_) => self.let_go = Some(Instant::now()),
                        // This process may be gone as soon as it is said.
                        Word::End if replaced => tracing::info!(
                            prepared = ?self.let_go.and_then(|at| at.checked_duration_since(self.started)),
                            stood_still = ?self.let_go.map(|at| at.elapsed()),
                            "another program has this window now"
                        ),
                        Word::End => {
                            tracing::info!("this window closed before another program had it");
                        }
                        _ => {}
                    }
                    tell(&self.old, word);
                }
                Act::TellNew(word) => {
                    if let Some(new) = &self.new {
                        tell(&new.speaker, word);
                    }
                }
                Act::EndNew => status = self.end_new(ended),
                Act::Watch { shown } => self.watch(shown, said),
                Act::Leave => {
                    tracing::warn!("this window did not let go in time");
                    if let Some(watcher) = &self.watched_by {
                        tell(watcher, Word::Closing);
                    }
                    // SAFETY: kill takes scalar arguments. Nothing that is
                    // written at an end is waited for: what this window owes
                    // is on disk as after any crash, and its next program
                    // already waits.
                    unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
                }
                Act::Over(outcome) => {
                    match outcome {
                        Outcome::Replaced | Outcome::Closed => {}
                        Outcome::Untouched(why) => {
                            tracing::warn!(%why, "this window keeps its program");
                        }
                        Outcome::Back(why) => {
                            tracing::warn!(
                                %why,
                                stood_still = ?self.let_go.map(|at| at.elapsed()),
                                "this window goes back to its program"
                            );
                        }
                    }
                    self.new = None;
                    self.attempt += 1;
                }
            }
        }
    }

    fn start(&mut self, program: &Program) {
        self.attempt += 1;
        (self.started, self.let_go) = (Instant::now(), None);
        let started = crate::descriptor::pipe(true).and_then(|(stop_read, stop_write)| {
            let (mut child, listener, speaker) = spawn(program)?;
            match listen(
                listener,
                self.say.clone(),
                Some(self.attempt),
                Some(stop_read),
            ) {
                Ok(listening) => {
                    self.new = Some(New {
                        child,
                        speaker,
                        stop: Some(stop_write),
                        listening: Some(listening),
                    });
                    Ok(())
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    Err(error)
                }
            }
        });
        if let Err(error) = started {
            // Heard like any other program that ends early.
            let _ = self.say.send(Said {
                attempt: Some(self.attempt),
                word: Some(Word::Cant(format!("its window didn't start: {error}"))),
            });
        }
    }

    /// Whatever only one of the programs can hold is free after this. Says how
    /// the new one ended if it did so by itself, as one that `ended` its words
    /// is about to.
    fn end_new(&mut self, ended: bool) -> Option<ExitStatus> {
        self.attempt += 1;
        let mut new = self.new.take()?;
        drop(new.stop.take());
        if let Some(listening) = new.listening.take() {
            let _ = listening.join();
        }
        let by_itself = ended
            && PinnedProcess::open_unreaped(new.child.id())
                .and_then(|process| process.wait_for_exit(ENDS))
                .unwrap_or(false);
        if !by_itself {
            let _ = new.child.kill();
        }
        let status = new.child.wait().ok();
        status.filter(|_| by_itself)
    }

    /// Stops and joins the reader thread for `self.new` so it can read no more
    /// bytes from the shared socket, then drains any words it already queued
    /// for this attempt. Returns `(saw_show, saw_closing)`.
    fn drain_new(&mut self, said: &Receiver<Said>) -> (bool, bool) {
        if let Some(new) = &mut self.new {
            drop(new.stop.take());
            if let Some(listening) = new.listening.take() {
                let _ = listening.join();
            }
        }
        let mut saw_show = false;
        let mut saw_closing = false;
        while let Ok(item) = said.try_recv() {
            if item.attempt == Some(self.attempt) {
                match item.word {
                    Some(Word::Show) => saw_show = true,
                    Some(Word::Closing) => saw_closing = true,
                    _ => {}
                }
            } else {
                self.pending.push_back(item);
            }
        }
        (saw_show, saw_closing)
    }

    /// Hands the conversation with the new program to a process that outlives
    /// this one.
    fn watch(&mut self, shown: bool, said: &Receiver<Said>) {
        let (saw_show, saw_closing) = self.drain_new(said);
        if saw_closing {
            return;
        }
        let shown = shown || saw_show;
        let Some(new) = &self.new else {
            return;
        };
        let started = new.speaker.share().and_then(|words| {
            let mut command = crate::control::window_program(&self.watcher);
            tell_tried(&mut command, self.follows);
            if shown {
                command.env_remove(UNSHOWN);
            } else {
                command.env(UNSHOWN, "1");
            }
            window_words::inherit(&mut command, words);
            command.spawn()
        });
        // The window has its new program either way.
        if let Err(error) = started {
            tracing::warn!(%error, "nobody sees to this window's new program");
        }
    }
}

/// Starts `program` with somebody to speak to.
fn spawn(program: &Program) -> io::Result<(Child, Listener, Speaker)> {
    let (host, guest) = window_words::pair()?;
    let (speaker, listener) = window_words::on(host)?;
    let mut command = crate::control::window_program(program);
    window_words::inherit(&mut command, guest);
    // The child's end closes here with `command`, so that its end is heard.
    Ok((command.spawn()?, listener, speaker))
}

fn tell(speaker: &Speaker, word: Word) {
    if let Err(error) = speaker.say(word) {
        // Its end is heard as well.
        tracing::debug!(%error, "a window's program did not hear its host");
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::window_words::{Facts, Inherited, Window as Named};

    const PART: &str = "CAGENTS_TEST_WINDOW_PART";
    /// Where a program that is started again leaves a trace.
    const TRACE: &str = "CAGENTS_TEST_WINDOW_TRACE";

    fn soon() -> Option<Instant> {
        Some(Instant::now() + crate::test_timing::EVENTUALLY)
    }

    /// This test itself, as the program that takes over.
    fn next(part: &str) -> Program {
        program(part, Path::new(""))
    }

    fn program(part: &str, trace: &Path) -> Program {
        Program {
            program: "/usr/bin/env".into(),
            arguments: [
                format!("{PART}={part}"),
                format!("{TRACE}={}", trace.display()),
                std::env::current_exe().unwrap().display().to_string(),
                "--exact".into(),
                "--nocapture".into(),
                "window_host::tests::the_next_program".into(),
            ]
            .into(),
        }
    }

    /// Does nothing by itself: the other tests start it as another process.
    #[test]
    fn the_next_program() {
        let Some(part) = std::env::var_os(PART) else {
            return;
        };
        // SAFETY: nothing else here reads the environment or has taken what
        // it names.
        let Inherited {
            words,
            tried,
            crashed,
            ..
        } = unsafe { Inherited::take() };
        let trace = std::env::var_os(TRACE).unwrap();
        if part == "again" {
            std::fs::write(trace, format!("{tried:?} {crashed:?}")).unwrap();
            return;
        }
        let words = words.unwrap();
        if part == "watches" {
            return watch(words, &program("again", Path::new(&trace)), tried);
        }
        if part == "hangs" {
            let (watched_by, _) = window_words::on(words).unwrap();
            let again = Path::new(&trace).with_extension("again");
            let (socket, _host) =
                start(program("watches", &again), Arc::default(), Some(watched_by)).unwrap();
            let (speaker, mut listener) = window_words::on(socket).unwrap();
            speaker
                .say(Word::Replace(program("inherits", Path::new(&trace)), None))
                .unwrap();
            let Heard::Word(Word::LetGo(_), _) = listener.hear(soon()) else {
                return;
            };
            // Never sends `Word::Gone`, so `Act::Leave` ends this process.
            let _ = listener.hear(Some(Instant::now() + swap::LET_GO * 3));
            return;
        }
        let (speaker, mut listener) = window_words::on(words).unwrap();
        if part == "cant" {
            speaker.say(Word::Cant("Not today".into())).unwrap();
        } else if part != "dies" {
            speaker.say(Word::Ready).unwrap();
        }
        if part == "dies" {
            return;
        }
        let Heard::Word(Word::Yours(facts), _) = listener.hear(soon()) else {
            return;
        };
        if part == "fails" {
            std::process::exit(3);
        }
        if part == "late-show-crashes" {
            assert_eq!(facts, Facts::new());
            std::thread::sleep(Duration::from_millis(100));
            speaker.say(Word::Show).unwrap();
            std::thread::sleep(Duration::from_millis(50));
            return;
        }
        if part == "closes-immediately" {
            assert_eq!(facts, Facts::new());
            let _ = speaker.say(Word::Show);
            let _ = speaker.say(Word::Closing);
            return;
        }
        if part == "inherits" {
            assert_eq!(facts, Facts::new());
            std::fs::write(trace, "inherits").unwrap();
            let _ = speaker.say(Word::Show);
            let _ = listener.hear(Some(Instant::now() + SETTLE / 20));
            let _ = speaker.say(Word::Closing);
            return;
        }
        assert_eq!(facts, facts_of_the_old_one());
        speaker.say(Word::Show).unwrap();
        // What has the window has it until somebody closes it, and says so.
        let Heard::Word(Word::End, _) = listener.hear(Some(Instant::now() + SETTLE / 20)) else {
            if part != "crashes" {
                speaker.say(Word::Closing).unwrap();
            }
            return;
        };
        speaker.say(Word::Closing).unwrap();
    }

    fn facts_of_the_old_one() -> Facts {
        Facts::from_iter([("focused".to_owned(), true.into())])
    }

    struct Window {
        speaker: Speaker,
        listener: Listener,
        host: OwnHost,
        trace: tempfile::TempDir,
    }

    impl Window {
        fn asks_for(part: &str) -> Self {
            let trace = tempfile::tempdir().unwrap();
            let again = trace.path().join("again");
            let (socket, host) = start(program("watches", &again), Arc::default(), None).unwrap();
            let (speaker, listener) = window_words::on(socket).unwrap();
            let named = Named {
                follows: Some(5),
                ..Named::default()
            };
            speaker.say(Word::Window(named)).unwrap();
            speaker
                .say(Word::Replace(program(part, &again), None))
                .unwrap();
            Self {
                speaker,
                listener,
                host,
                trace,
            }
        }

        fn hears(&mut self) -> Word {
            match self.listener.hear(soon()) {
                Heard::Word(word, _) => word,
                other => panic!("expected a word, not {other:?}"),
            }
        }

        /// What the program before is started again with after this, if it is.
        fn leaves(self) -> Option<String> {
            self.speaker.hang_up();
            self.host.wait();
            let again = self.trace.path().join("again");
            let until = Instant::now() + SETTLE / 5;
            while Instant::now() < until {
                match std::fs::read_to_string(&again) {
                    Ok(tried) if !tried.is_empty() => return Some(tried),
                    _ => std::thread::sleep(HANDS),
                }
            }
            None
        }
    }

    #[test]
    fn a_window_goes_to_the_next_program() {
        let again = r#"Some(5) Some("its window ended right after it opened")"#;
        for (part, again) in [("takes over", None), ("crashes", Some(again))] {
            let mut window = Window::asks_for(part);
            assert_eq!(window.hears(), Word::LetGo(None));
            window
                .speaker
                .say(Word::Gone(facts_of_the_old_one()))
                .unwrap();
            assert_eq!(window.hears(), Word::End);
            assert_eq!(window.leaves().as_deref(), again, "{part}");
        }
    }

    #[test]
    fn a_window_whose_next_program_fails_stays_and_can_ask_again() {
        let mut window = Window::asks_for("fails");
        assert_eq!(window.hears(), Word::LetGo(None));
        window.speaker.say(Word::Gone(Facts::new())).unwrap();
        let how = "its window ended before its first picture (exit status: 3)";
        assert_eq!(window.hears(), Word::Stay(None, Some(how.into())));

        window
            .speaker
            .say(Word::Replace(next("takes over"), None))
            .unwrap();
        assert_eq!(window.hears(), Word::LetGo(None));
        window
            .speaker
            .say(Word::Gone(facts_of_the_old_one()))
            .unwrap();
        assert_eq!(window.hears(), Word::End);
        window.leaves();
    }

    /// The window hears no more of a program that is never ready than that
    /// nothing comes of it.
    #[test]
    fn a_program_that_is_never_ready_changes_nothing() {
        // One that ends without a word and in order didn't crash.
        for (part, how) in [("cant", Some("Not today")), ("dies", None)] {
            let mut window = Window::asks_for(part);
            assert_eq!(
                window.hears(),
                Word::Stay(None, how.map(str::to_owned)),
                "{part}"
            );
            window
                .speaker
                .say(Word::Replace(
                    Program {
                        program: "/nonexistent/cagents-ui".into(),
                        arguments: Vec::new(),
                    },
                    None,
                ))
                .unwrap();
            assert!(matches!(window.hears(), Word::Stay(None, Some(_))));
            window
                .speaker
                .say(Word::Replace(next("takes over"), None))
                .unwrap();
            assert_eq!(window.hears(), Word::LetGo(None));
            window
                .speaker
                .say(Word::Gone(facts_of_the_old_one()))
                .unwrap();
            assert_eq!(window.hears(), Word::End);
            window.leaves();
        }
    }

    #[test]
    fn a_window_that_closes_meanwhile_takes_the_next_program_with_it() {
        let window = Window::asks_for("takes over");
        window.speaker.say(Word::Closing).unwrap();
        window.leaves();
    }

    /// It would have said so if the person had closed the window.
    #[test]
    fn a_window_whose_program_fails_meanwhile_goes_on_in_the_next_one() {
        let window = Window::asks_for("inherits");
        assert_eq!(window.leaves().as_deref(), Some("inherits"));
    }

    /// Whatever the person holds in the old window is waited for.
    #[test]
    fn a_hand_on_the_window_is_waited_for() {
        let hands = Arc::new(AtomicBool::new(true));
        let (socket, host) = start(Program::default(), hands, None).unwrap();
        let (speaker, mut listener) = window_words::on(socket).unwrap();
        let asked = Instant::now();
        speaker
            .say(Word::Replace(next("takes over"), None))
            .unwrap();
        assert!(matches!(
            listener.hear(soon()),
            Heard::Word(Word::LetGo(None), _)
        ));
        assert!(asked.elapsed() >= swap::HOLD);
        speaker.say(Word::Closing).unwrap();
        speaker.hang_up();
        host.wait();
    }

    #[test]
    fn the_watchers_settle_time_counts_from_the_first_picture() {
        let opens = Duration::from_secs(5);
        let settle = Duration::from_millis(400);
        let wait_trace = |path: &Path| {
            let until = Instant::now() + crate::test_timing::EVENTUALLY;
            while Instant::now() < until {
                if let Ok(text) = std::fs::read_to_string(path)
                    && !text.is_empty()
                {
                    return Some(text);
                }
                std::thread::sleep(HANDS);
            }
            None
        };

        // Slow startup longer than `settle`, then a crash right after `Show`:
        // the 10-second window starts at `Show`, so the crash is caught.
        let trace = tempfile::tempdir().unwrap();
        let again = trace.path().join("again");
        let (watcher_end, guest_end) = window_words::pair().unwrap();
        let (guest, _) = window_words::on(guest_end).unwrap();
        let again_program = program("again", &again);
        let watching = std::thread::spawn(move || {
            watch_for(watcher_end, &again_program, Some(5), false, opens, settle)
        });
        std::thread::sleep(settle + Duration::from_millis(100));
        guest.say(Word::Show).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        drop(guest);
        watching.join().unwrap();
        assert_eq!(
            wait_trace(&again).as_deref(),
            Some(r#"Some(5) Some("its window ended right after it opened")"#)
        );

        // Slow startup longer than `settle`, then survives past `settle` after
        // `Show`: watcher waits the full `settle` after `Show` and does not
        // restart `again`.
        let trace = tempfile::tempdir().unwrap();
        let again = trace.path().join("again");
        let (watcher_end, guest_end) = window_words::pair().unwrap();
        let (guest, _) = window_words::on(guest_end).unwrap();
        let again_program = program("again", &again);
        let watching = std::thread::spawn(move || {
            watch_for(watcher_end, &again_program, Some(5), false, opens, settle)
        });
        std::thread::sleep(settle + Duration::from_millis(100));
        let shown_at = Instant::now();
        guest.say(Word::Show).unwrap();
        watching.join().unwrap();
        assert!(shown_at.elapsed() >= settle);
        assert!(!again.exists());
        drop(guest);

        // Crash before `Show` after more than `settle`: still caught as a crash.
        let trace = tempfile::tempdir().unwrap();
        let again = trace.path().join("again");
        let (watcher_end, guest_end) = window_words::pair().unwrap();
        let (guest, _) = window_words::on(guest_end).unwrap();
        let again_program = program("again", &again);
        let watching = std::thread::spawn(move || {
            watch_for(watcher_end, &again_program, Some(5), false, opens, settle)
        });
        std::thread::sleep(settle + Duration::from_millis(100));
        drop(guest);
        watching.join().unwrap();
        assert_eq!(
            wait_trace(&again).as_deref(),
            Some(r#"Some(5) Some("its window ended before its first picture")"#)
        );

        // Clean `Closing` before `Show`: does not restart `again`.
        let trace = tempfile::tempdir().unwrap();
        let again = trace.path().join("again");
        let (watcher_end, guest_end) = window_words::pair().unwrap();
        let (guest, _) = window_words::on(guest_end).unwrap();
        let again_program = program("again", &again);
        let watching = std::thread::spawn(move || {
            watch_for(watcher_end, &again_program, Some(5), false, opens, settle)
        });
        guest.say(Word::Closing).unwrap();
        drop(guest);
        watching.join().unwrap();
        assert!(!again.exists());
    }

    /// When the old program ends before the new one shows its first picture,
    /// `Host::watch` stops and joins its own listener before spawning the
    /// watcher, so `Word::Show` and `Word::Closing` are never stolen or lost.
    #[test]
    fn old_ending_hands_the_socket_cleanly_to_the_watcher() {
        // `late-show-crashes` sends `Word::Show` after `OldEnded` and then
        // crashes. If the old host's listener stole `Word::Show`, the watcher
        // would report "before its first picture" instead of "right after it opened".
        let window = Window::asks_for("late-show-crashes");
        assert_eq!(
            window.leaves().as_deref(),
            Some(r#"Some(5) Some("its window ended right after it opened")"#)
        );

        // `closes-immediately` sends `Word::Show` and `Word::Closing` back to
        // back and exits cleanly; the watcher must not treat it as a crash.
        let window = Window::asks_for("closes-immediately");
        assert_eq!(window.leaves(), None);
    }

    #[test]
    fn a_program_ended_by_leave_tells_its_watcher_it_closes() {
        use std::os::unix::process::ExitStatusExt as _;

        let trace = tempfile::tempdir().unwrap();
        let inherited_trace = trace.path().join("inherits");
        let (watcher_end, child_end) = window_words::pair().unwrap();
        let mut command = crate::control::window_program(&program("hangs", &inherited_trace));
        window_words::inherit(&mut command, child_end);
        let mut child = command.spawn().unwrap();
        drop(command);

        let (_, mut watcher) = window_words::on(watcher_end).unwrap();
        let deadline = Instant::now() + swap::LET_GO + crate::test_timing::EVENTUALLY;
        assert!(matches!(
            watcher.hear(Some(deadline)),
            Heard::Word(Word::Closing, _)
        ));
        let status = child.wait().unwrap();
        assert_eq!(status.signal(), Some(libc::SIGKILL));

        let until = Instant::now() + crate::test_timing::EVENTUALLY;
        let mut inherited = None;
        while Instant::now() < until {
            if let Ok(text) = std::fs::read_to_string(&inherited_trace)
                && !text.is_empty()
            {
                inherited = Some(text);
                break;
            }
            std::thread::sleep(HANDS);
        }
        assert_eq!(inherited.as_deref(), Some("inherits"));
    }
}

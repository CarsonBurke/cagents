//! What a window's program and its *host* say to each other.
//!
//! The host is whoever starts the program that takes a window over: the old
//! program of the window itself, or a keeper that outlives them both. Neither
//! end asks which of them it speaks with.
//!
//! One JSON object per line over a socket pair. The two ends may be of
//! different versions, so what an end doesn't know it skips, a line that can't
//! be read included, and a word is only ever added.

use std::{
    collections::VecDeque,
    fmt, io,
    os::{
        fd::{AsFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::descriptor_frame::{ANCILLARY_BYTES, receive_now, send_with_fds_until};

/// `WAYLAND,WORDS`: two inherited descriptors, the first empty without a
/// keeper.
pub const VARIABLE: &str = "CAGENTS_WINDOW_KEEPER";

/// Set for a window's program that is started again because the next one
/// failed: the run of the service, by process number, that it doesn't try to
/// follow once more.
pub const TRIED: &str = "CAGENTS_WINDOW_TRIED";

/// More than any window has to say at once.
const MOST_BYTES: usize = 64 << 20;
/// How long the other end may take to read what it is told.
const PATIENCE: Duration = Duration::from_secs(2);

/// What only the memory of a window's program holds, by name. Whoever reads
/// one takes a missing fact for an unknown one.
pub type Facts = serde_json::Map<String, Value>;

/// Which program to run.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Program {
    pub program: PathBuf,
    pub arguments: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Window {
    pub slot: String,
    /// How to start this window again after a crash.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub arguments: Vec<String>,
    /// The process number of the service this window tries to follow, for
    /// [`TRIED`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub follows: Option<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Word {
    /// A window: it has the lease, and what a host needs to start it again.
    /// Said once more whenever that changes.
    Window(Window),
    /// A window: what I close now is meant. An end without it is a crash.
    Closing,
    /// A window: start this beside me.
    Replace(Program),
    /// A window: end the one I asked for.
    Withdraw,
    /// The new program: everything is prepared, give me the window.
    Ready,
    /// The new program: end me, in one sentence why. Nothing has happened.
    Cant(String),
    /// The new program: my first picture is there.
    Show,
    /// To the old program: finish your saves and release what only one program
    /// can hold.
    LetGo,
    /// The old program: released.
    Gone(Facts),
    /// To the new program: the window is yours, and this is what the old one
    /// said, nothing if it crashed.
    Yours(Facts),
    /// To either: the window is no longer yours, end at once.
    End,
    /// To the old program: the new one failed, take everything back.
    Stay,
    /// To either: close as the person would, the session or somebody ends the
    /// window.
    Leave,
    /// To either: the host itself can't go on.
    Failed(String),
}

/// How a word travels.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Line {
    #[serde(skip_serializing_if = "Option::is_none")]
    window: Option<Window>,
    #[serde(skip_serializing_if = "is_false")]
    closing: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    replace: Option<Program>,
    #[serde(skip_serializing_if = "is_false")]
    withdraw: bool,
    #[serde(skip_serializing_if = "is_false")]
    ready: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    cant: Option<String>,
    #[serde(skip_serializing_if = "is_false")]
    show: bool,
    #[serde(skip_serializing_if = "is_false")]
    let_go: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    gone: Option<Facts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    yours: Option<Facts>,
    #[serde(skip_serializing_if = "is_false")]
    end: bool,
    #[serde(skip_serializing_if = "is_false")]
    stay: bool,
    #[serde(skip_serializing_if = "is_false")]
    leave: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    failed: Option<String>,
    /// How many descriptors come with this line. Where in the stream they
    /// arrive differs between systems, but not their order.
    #[serde(skip_serializing_if = "is_zero")]
    descriptors: usize,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(value: &bool) -> bool {
    !value
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(value: &usize) -> bool {
    *value == 0
}

impl From<Word> for Line {
    fn from(word: Word) -> Self {
        let mut line = Self::default();
        match word {
            Word::Window(window) => line.window = Some(window),
            Word::Closing => line.closing = true,
            Word::Replace(program) => line.replace = Some(program),
            Word::Withdraw => line.withdraw = true,
            Word::Ready => line.ready = true,
            Word::Cant(why) => line.cant = Some(why),
            Word::Show => line.show = true,
            Word::LetGo => line.let_go = true,
            Word::Gone(facts) => line.gone = Some(facts),
            Word::Yours(facts) => line.yours = Some(facts),
            Word::End => line.end = true,
            Word::Stay => line.stay = true,
            Word::Leave => line.leave = true,
            Word::Failed(why) => line.failed = Some(why),
        }
        line
    }
}

impl Line {
    fn word(self) -> Option<Word> {
        Some(match self {
            Self {
                window: Some(window),
                ..
            } => Word::Window(window),
            Self { closing: true, .. } => Word::Closing,
            Self {
                replace: Some(program),
                ..
            } => Word::Replace(program),
            Self { withdraw: true, .. } => Word::Withdraw,
            Self { ready: true, .. } => Word::Ready,
            Self {
                cant: Some(why), ..
            } => Word::Cant(why),
            Self { show: true, .. } => Word::Show,
            Self { let_go: true, .. } => Word::LetGo,
            Self {
                gone: Some(facts), ..
            } => Word::Gone(facts),
            Self {
                yours: Some(facts), ..
            } => Word::Yours(facts),
            Self { end: true, .. } => Word::End,
            Self { stay: true, .. } => Word::Stay,
            Self { leave: true, .. } => Word::Leave,
            Self {
                failed: Some(why), ..
            } => Word::Failed(why),
            _ => return None,
        })
    }
}

/// Says words, whole ones from any thread.
#[derive(Clone)]
pub struct Speaker(Arc<Mutex<UnixStream>>);

impl fmt::Debug for Speaker {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Speaker")
    }
}

impl Speaker {
    pub fn say(&self, word: Word) -> io::Result<()> {
        self.say_with(word, &[])
    }

    /// [`Self::say`], with `descriptors` for the other end to own.
    pub fn say_with(&self, word: Word, descriptors: &[BorrowedFd<'_>]) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(&Line {
            descriptors: descriptors.len(),
            ..word.into()
        })?;
        bytes.push(b'\n');
        let socket = self.0.lock().unwrap_or_else(|poison| poison.into_inner());
        send_with_fds_until(&socket, &bytes, descriptors, Instant::now() + PATIENCE)
            .map_err(io::Error::other)
    }

    /// This end of the conversation, for another process to go on with.
    pub fn share(&self) -> io::Result<UnixStream> {
        let socket = self.0.lock().unwrap_or_else(|poison| poison.into_inner());
        socket.try_clone()
    }

    /// Ends the conversation: the other end hears nothing more, and
    /// [`Listener::hear`] here ends too.
    pub fn hang_up(&self) {
        let socket = self.0.lock().unwrap_or_else(|poison| poison.into_inner());
        let _ = socket.shutdown(std::net::Shutdown::Both);
    }
}

/// What came of listening.
#[derive(Debug)]
pub enum Heard {
    Word(Word, Vec<OwnedFd>),
    /// Nothing until the deadline.
    Nothing,
    /// The other end is gone.
    End,
}

/// Hears words. One thread does.
pub struct Listener {
    socket: UnixStream,
    unread: Vec<u8>,
    /// How much of `unread` is known to hold no end of a line.
    searched: usize,
    descriptors: VecDeque<OwnedFd>,
    ended: bool,
}

/// Two ends of one conversation in this process.
pub fn pair() -> io::Result<(UnixStream, UnixStream)> {
    UnixStream::pair()
}

/// Both halves of one end.
pub fn on(socket: UnixStream) -> io::Result<(Speaker, Listener)> {
    let speaker = Speaker(Arc::new(Mutex::new(socket.try_clone()?)));
    Ok((
        speaker,
        Listener {
            socket,
            unread: Vec::new(),
            searched: 0,
            descriptors: VecDeque::new(),
            ended: false,
        },
    ))
}

impl Listener {
    /// Waits for the next word, until `deadline` where there is one.
    pub fn hear(&mut self, deadline: Option<Instant>) -> Heard {
        loop {
            if let Some((word, descriptors)) = self.next_word() {
                return Heard::Word(word, descriptors);
            }
            if self.ended {
                return Heard::End;
            }
            match crate::descriptor::wait_for_activity(self.socket.as_fd(), libc::POLLIN, deadline)
            {
                Ok(true) => self.read(),
                Ok(false) => return Heard::Nothing,
                Err(error) => {
                    tracing::warn!(%error, "could not wait for a window's words");
                    self.ended = true;
                }
            }
        }
    }

    /// The next whole word that has arrived.
    fn next_word(&mut self) -> Option<(Word, Vec<OwnedFd>)> {
        while let Some(more) = self.unread[self.searched..]
            .iter()
            .position(|&byte| byte == b'\n')
        {
            let line: Vec<u8> = self.unread.drain(..=self.searched + more).collect();
            self.searched = 0;
            // A field may have changed its shape in a way this end can't read.
            let line: Line = match serde_json::from_slice(&line) {
                Ok(line) => line,
                Err(error) => {
                    tracing::warn!(%error, "skipped what a window said");
                    continue;
                }
            };
            let count = line.descriptors.min(self.descriptors.len());
            let descriptors = self.descriptors.drain(..count).collect();
            if let Some(word) = line.word() {
                return Some((word, descriptors));
            }
        }
        self.searched = self.unread.len();
        None
    }

    fn read(&mut self) {
        let mut buffer = [0; 16 * 1024];
        let mut descriptors = Vec::new();
        let read = receive_now(&self.socket, &mut buffer, &mut descriptors, ANCILLARY_BYTES);
        self.descriptors.extend(descriptors);
        match read {
            Ok(None) => {}
            Ok(Some(0)) => self.ended = true,
            Ok(Some(count)) => {
                self.unread.extend_from_slice(&buffer[..count]);
                if self.unread.len() > MOST_BYTES {
                    tracing::warn!("a window's words don't end");
                    self.ended = true;
                }
            }
            Err(error) => {
                // A closed end that left something unread resets the stream.
                tracing::debug!(%error, "a window's words ended");
                self.ended = true;
            }
        }
    }
}

/// What a program was started with besides its arguments.
#[derive(Debug, Default)]
pub struct Inherited {
    /// The compositor to draw at, from a keeper.
    pub wayland: Option<OwnedFd>,
    pub words: Option<UnixStream>,
    /// See [`TRIED`].
    pub tried: Option<u32>,
}

impl Inherited {
    /// Takes what [`VARIABLE`] and [`TRIED`] say, once: nothing this program
    /// starts sees them.
    ///
    /// # Safety
    ///
    /// Only the first thing in `main`, before any other thread and before
    /// anything else has opened a descriptor or read the environment.
    pub unsafe fn take() -> Self {
        let take = |name| {
            let value = std::env::var(name).ok();
            // SAFETY: the caller promises that no other thread reads it.
            unsafe { std::env::remove_var(name) };
            value
        };
        let tried = take(TRIED).and_then(|run| run.parse().ok());
        let Some((wayland, words)) = take(VARIABLE).as_deref().and_then(numbers) else {
            return Self {
                tried,
                ..Self::default()
            };
        };
        Self {
            tried,
            // SAFETY: whoever started this process opened them for it, and
            // the variable that names them is gone.
            wayland: wayland.map(|number| unsafe { owned(number) }),
            words: words
                .filter(|&number| crate::descriptor::validate_connected_unix_stream(number).is_ok())
                .map(|number| UnixStream::from(unsafe { owned(number) })),
        }
    }
}

/// The two numbers of [`VARIABLE`], each of which may be empty.
fn numbers(value: &str) -> Option<(Option<RawFd>, Option<RawFd>)> {
    let (wayland, words) = value.split_once(',')?;
    let number = |text: &str| {
        if text.is_empty() {
            Some(None)
        } else {
            text.parse().ok().filter(|&number| number > 2).map(Some)
        }
    };
    Some((number(wayland)?, number(words)?))
}

/// # Safety
///
/// `number` is open and nobody else's.
unsafe fn owned(number: RawFd) -> OwnedFd {
    // Programs started from here must not inherit it in turn.
    // SAFETY: fcntl takes scalar arguments.
    unsafe { libc::fcntl(number, libc::F_SETFD, libc::FD_CLOEXEC) };
    // SAFETY: the caller's promise.
    unsafe { OwnedFd::from_raw_fd(number) }
}

/// Lets `command` inherit `words`, and tells it so. `command` must close every
/// other descriptor before this hook runs, or none.
pub fn inherit(command: &mut std::process::Command, words: UnixStream) {
    use std::os::unix::process::CommandExt as _;

    let words = OwnedFd::from(words).into_raw_fd();
    command.env(VARIABLE, format!(",{words}"));
    // SAFETY: the hook only calls fcntl. The descriptor belongs to `command`
    // from here on, which closes it when it is dropped.
    let owned = unsafe { OwnedFd::from_raw_fd(words) };
    unsafe {
        command.pre_exec(move || {
            use std::os::fd::AsRawFd as _;

            if libc::fcntl(owned.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};

    fn soon() -> Option<Instant> {
        Some(Instant::now() + crate::test_timing::EVENTUALLY)
    }

    fn heard(listener: &mut Listener) -> (Word, Vec<OwnedFd>) {
        match listener.hear(soon()) {
            Heard::Word(word, descriptors) => (word, descriptors),
            other => panic!("expected a word, not {other:?}"),
        }
    }

    #[test]
    fn every_word_arrives_as_it_was_said() {
        let facts = Facts::from_iter([("size".to_owned(), serde_json::json!([800, 600]))]);
        let words = [
            Word::Window(Window {
                slot: "primary".into(),
                arguments: vec!["--window".into(), "primary".into()],
                follows: Some(41),
            }),
            Word::Closing,
            Word::Replace(Program {
                program: "/versions/2/bin/cagents-ui".into(),
                arguments: vec!["--window".into(), "primary".into(), "--take-over".into()],
            }),
            Word::Withdraw,
            Word::Ready,
            Word::Cant("The settings can't be read".into()),
            Word::Show,
            Word::LetGo,
            Word::Gone(facts.clone()),
            Word::Yours(facts),
            Word::Yours(Facts::new()),
            Word::End,
            Word::Stay,
            Word::Leave,
            Word::Failed("No more memory".into()),
        ];
        let (here, there) = pair().unwrap();
        let (speaker, _) = on(here).unwrap();
        let (_, mut listener) = on(there).unwrap();
        for word in words {
            speaker.say(word.clone()).unwrap();
            assert_eq!(heard(&mut listener).0, word);
        }
        assert!(matches!(
            listener.hear(Some(Instant::now())),
            Heard::Nothing
        ));
    }

    /// The words of version 0.2.20, which every later version must read.
    #[test]
    fn the_first_words_stay_readable() {
        let (mut here, there) = pair().unwrap();
        let (_, mut listener) = on(there).unwrap();
        for (line, word) in [
            (
                r#"{"window":{"slot":"window-2"}}"#,
                Word::Window(Window {
                    slot: "window-2".into(),
                    ..Window::default()
                }),
            ),
            (r#"{"closing":true}"#, Word::Closing),
            (
                r#"{"replace":{"program":"/t/bin/cagents-ui","arguments":["--take-over"]}}"#,
                Word::Replace(Program {
                    program: "/t/bin/cagents-ui".into(),
                    arguments: vec!["--take-over".into()],
                }),
            ),
            (r#"{"withdraw":true}"#, Word::Withdraw),
            (r#"{"ready":true}"#, Word::Ready),
            (r#"{"cant":"No"}"#, Word::Cant("No".into())),
            (r#"{"show":true}"#, Word::Show),
            (r#"{"let_go":true}"#, Word::LetGo),
            (r#"{"gone":{}}"#, Word::Gone(Facts::new())),
            (r#"{"yours":{}}"#, Word::Yours(Facts::new())),
            (r#"{"end":true}"#, Word::End),
            (r#"{"stay":true}"#, Word::Stay),
            (r#"{"leave":true}"#, Word::Leave),
            (r#"{"failed":"No"}"#, Word::Failed("No".into())),
        ] {
            writeln!(here, "{line}").unwrap();
            assert_eq!(heard(&mut listener).0, word, "{line}");
        }
    }

    #[test]
    fn what_another_version_adds_is_skipped() {
        let (mut here, there) = pair().unwrap();
        let (_, mut listener) = on(there).unwrap();
        here.write_all(
            concat!(
                "{\"dance\":{\"steps\":3}}\n",
                "{\"ready\":false}\n",
                "{\"let_go\":{\"in\":\"another shape\"}}\n",
                "not JSON\n",
                "{\"show\":true,\"since\":12}\n",
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(heard(&mut listener).0, Word::Show);
    }

    #[test]
    fn words_arrive_whole_in_pieces_and_at_once() {
        let (mut here, there) = pair().unwrap();
        let (_, mut listener) = on(there).unwrap();
        here.write_all(b"{\"rea").unwrap();
        assert!(matches!(
            listener.hear(Some(Instant::now() + Duration::from_millis(20))),
            Heard::Nothing
        ));
        here.write_all(b"dy\":true}\n{\"show\":true}\n").unwrap();
        drop(here);
        assert_eq!(heard(&mut listener).0, Word::Ready);
        assert_eq!(heard(&mut listener).0, Word::Show);
        assert!(matches!(listener.hear(soon()), Heard::End));
        assert!(matches!(listener.hear(None), Heard::End));
    }

    #[test]
    fn a_large_word_arrives_while_it_is_said() {
        let (here, there) = pair().unwrap();
        let (speaker, _) = on(here).unwrap();
        let (_, mut listener) = on(there).unwrap();
        let facts = Facts::from_iter([("undo".to_owned(), Value::from("x".repeat(4 << 20)))]);
        let said = facts.clone();
        let saying = std::thread::spawn(move || speaker.say(Word::Gone(said)));
        assert_eq!(heard(&mut listener).0, Word::Gone(facts));
        saying.join().unwrap().unwrap();
    }

    #[test]
    fn descriptors_stay_with_their_word() {
        let (here, there) = pair().unwrap();
        let (speaker, _) = on(here).unwrap();
        let (_, mut listener) = on(there).unwrap();
        let (mut first, first_end) = pair().unwrap();
        let (mut second, second_end) = pair().unwrap();
        speaker.say(Word::Ready).unwrap();
        speaker
            .say_with(Word::Gone(Facts::new()), &[first_end.as_fd()])
            .unwrap();
        speaker
            .say_with(Word::Show, &[second_end.as_fd(), first_end.as_fd()])
            .unwrap();
        speaker.say(Word::Closing).unwrap();
        drop((first_end, second_end));

        assert_eq!(heard(&mut listener).1.len(), 0);
        let (word, mut of_gone) = heard(&mut listener);
        assert_eq!(word, Word::Gone(Facts::new()));
        assert_eq!(of_gone.len(), 1);
        let (word, mut of_show) = heard(&mut listener);
        assert_eq!(word, Word::Show);
        assert_eq!(of_show.len(), 2);
        assert_eq!(heard(&mut listener).1.len(), 0);

        UnixStream::from(of_gone.remove(0)).write_all(b"1").unwrap();
        UnixStream::from(of_show.remove(0)).write_all(b"2").unwrap();
        let mut byte = [0];
        first.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"1");
        second.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"2");
    }

    #[test]
    fn the_variable_names_two_descriptors_or_one() {
        assert_eq!(numbers("6,7"), Some((Some(6), Some(7))));
        assert_eq!(numbers(",7"), Some((None, Some(7))));
        assert_eq!(numbers("6,"), Some((Some(6), None)));
        for damaged in ["", "7", "1,7", ",x", "-6,7"] {
            assert_eq!(numbers(damaged), None, "{damaged:?}");
        }
    }

    #[test]
    fn a_program_inherits_its_end_and_nothing_else() {
        const CHILD: &str = "CAGENTS_TEST_WINDOW_WORDS";
        if std::env::var_os(CHILD).is_some() {
            // SAFETY: this process runs this test alone.
            let inherited = unsafe { Inherited::take() };
            assert!(inherited.wayland.is_none());
            assert!(std::env::var_os(VARIABLE).is_none());
            let (speaker, mut listener) = on(inherited.words.unwrap()).unwrap();
            speaker.say(Word::Ready).unwrap();
            assert_eq!(heard(&mut listener).0, Word::Yours(Facts::new()));
            speaker.say(Word::Show).unwrap();
            return;
        }
        let (here, there) = pair().unwrap();
        let name = std::thread::current().name().unwrap().to_owned();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", &name, "--test-threads=1"])
            .env(CHILD, "1")
            .stdout(std::process::Stdio::null());
        inherit(&mut command, there);
        let mut child = command.spawn().unwrap();
        // Its end closes with it, not with this process's copy.
        drop(command);
        let (speaker, mut listener) = on(here).unwrap();
        assert_eq!(heard(&mut listener).0, Word::Ready);
        speaker.say(Word::Yours(Facts::new())).unwrap();
        assert_eq!(heard(&mut listener).0, Word::Show);
        assert!(matches!(listener.hear(soon()), Heard::End));
        assert!(child.wait().unwrap().success());
    }
}

//! What a window's program and its *host* say to each other.
//!
//! The host is whoever starts the program that takes a window over: the old
//! program of the window itself, or a keeper that outlives them both. Neither
//! end asks which of them it speaks with.
//!
//! One JSON object per line over a socket pair, each with one word. The two
//! ends may be of different versions, so what an end doesn't know it skips, a
//! line that can't be read included, and words and fields are only ever added.

use std::{
    collections::VecDeque,
    fmt, io,
    os::{
        fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::descriptor_frame::{ANCILLARY_BYTES, receive_now, send_with_fds_until};

/// `WAYLAND,WORDS`: two inherited sockets, the first empty without a keeper.
/// What a later version puts behind them is skipped.
pub const VARIABLE: &str = "CAGENTS_WINDOW_KEEPER";

/// Set for a window's program that is started again because the next one
/// failed: the run of the service, by process number, that it doesn't try to
/// follow once more.
pub const TRIED: &str = "CAGENTS_WINDOW_TRIED";

/// Set for a window's program that is started because the one before it
/// crashed: how, in one clause.
pub const AFTER_CRASH: &str = "CAGENTS_WINDOW_CRASHED";

/// More than any window has to say at once. Hearing more ends the
/// conversation.
pub const MOST_BYTES: usize = 64 << 20;
/// How long the other end may take to read what it is told.
const PATIENCE: Duration = Duration::from_secs(5);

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

/// What a window calls one of its wishes for another program. The host repeats
/// it in what it says of that wish, so that the window can tell an answer to
/// one it has taken back since. Nothing from an end that doesn't number them.
pub type Ask = Option<u64>;

#[derive(Clone, Debug, PartialEq)]
pub enum Word {
    /// A window: it has the lease, and what a host needs to start it again.
    /// Said once more whenever that changes.
    Window(Window),
    /// A window: what I close now is meant. An end without it is a crash.
    Closing,
    /// A window: start this beside me, instead of what I asked for before.
    Replace(Program, Ask),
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
    LetGo(Ask),
    /// The old program: released.
    Gone(Facts),
    /// The old program, after [`Self::Stay`]: another one has changed what I
    /// released, so start my program anew, as after a crash. I end now.
    Again,
    /// To the new program: the window is yours, and this is what the old one
    /// said, nothing if it crashed.
    Yours(Facts),
    /// To either: the window is no longer yours, end at once.
    End,
    /// To the old program: the new one failed, take everything back. In one
    /// sentence why if it crashed or said [`Self::Cant`]: being too slow is
    /// the computer's fault as often as the version's.
    Stay(Ask, Option<String>),
    /// To either: close as the person would, the session or somebody ends the
    /// window.
    Leave,
    /// To either: the host itself can't go on.
    Failed(String),
}

/// How many descriptors come with a line. Where in the stream they arrive
/// differs between systems, but not their order.
const DESCRIPTORS: &str = "descriptors";
/// The [`Ask`] a line is about.
const ASK: &str = "ask";
/// How the new program ended, beside `stay`.
const CRASHED: &str = "crashed";

impl Word {
    /// The name this word travels under, and what goes with it.
    fn written(self) -> serde_json::Result<(&'static str, Value)> {
        Ok(match self {
            Self::Window(window) => ("window", serde_json::to_value(window)?),
            Self::Closing => ("closing", true.into()),
            Self::Replace(program, _) => ("replace", serde_json::to_value(program)?),
            Self::Withdraw => ("withdraw", true.into()),
            Self::Ready => ("ready", true.into()),
            Self::Cant(why) => ("cant", why.into()),
            Self::Show => ("show", true.into()),
            Self::LetGo(_) => ("let_go", true.into()),
            Self::Gone(facts) => ("gone", facts.into()),
            Self::Again => ("again", true.into()),
            Self::Yours(facts) => ("yours", facts.into()),
            Self::End => ("end", true.into()),
            Self::Stay(..) => ("stay", true.into()),
            Self::Leave => ("leave", true.into()),
            Self::Failed(why) => ("failed", why.into()),
        })
    }

    /// [`Self::written`] read again, unless this version doesn't know it.
    fn read(name: &str, value: Value, ask: Ask, crashed: Option<&str>) -> Option<Self> {
        Some(match (name, value) {
            ("window", window) => Self::Window(serde_json::from_value(window).ok()?),
            ("closing", Value::Bool(true)) => Self::Closing,
            ("replace", program) => Self::Replace(serde_json::from_value(program).ok()?, ask),
            ("withdraw", Value::Bool(true)) => Self::Withdraw,
            ("ready", Value::Bool(true)) => Self::Ready,
            ("cant", Value::String(why)) => Self::Cant(why),
            ("show", Value::Bool(true)) => Self::Show,
            ("let_go", Value::Bool(true)) => Self::LetGo(ask),
            ("gone", Value::Object(facts)) => Self::Gone(facts),
            ("again", Value::Bool(true)) => Self::Again,
            ("yours", Value::Object(facts)) => Self::Yours(facts),
            ("end", Value::Bool(true)) => Self::End,
            ("stay", Value::Bool(true)) => Self::Stay(ask, crashed.map(str::to_owned)),
            ("leave", Value::Bool(true)) => Self::Leave,
            ("failed", Value::String(why)) => Self::Failed(why),
            _ => return None,
        })
    }

    fn line(self, descriptors: usize) -> serde_json::Result<Vec<u8>> {
        let mut line = Facts::new();
        if let Self::Replace(_, Some(ask)) | Self::LetGo(Some(ask)) | Self::Stay(Some(ask), _) =
            &self
        {
            line.insert(ASK.to_owned(), (*ask).into());
        }
        if let Self::Stay(_, Some(crashed)) = &self {
            line.insert(CRASHED.to_owned(), crashed.as_str().into());
        }
        let (name, value) = self.written()?;
        line.insert(name.to_owned(), value);
        if descriptors > 0 {
            line.insert(DESCRIPTORS.to_owned(), descriptors.into());
        }
        let mut bytes = serde_json::to_vec(&line)?;
        bytes.push(b'\n');
        Ok(bytes)
    }
}

/// Says words, whole ones from any thread.
#[derive(Clone)]
pub struct Speaker(Arc<Line>);

struct Line {
    socket: UnixStream,
    /// Held while a word is said.
    turn: Mutex<()>,
}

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
    ///
    /// Where a word can't be said the conversation is over, as half of one may
    /// have arrived. Only a word of more than [`MOST_BYTES`] is refused and
    /// nothing else happens.
    pub fn say_with(&self, word: Word, descriptors: &[BorrowedFd<'_>]) -> io::Result<()> {
        let bytes = word.line(descriptors.len())?;
        if bytes.len() > MOST_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a window has too much to say",
            ));
        }
        let _turn = self.turn();
        let until = Instant::now() + PATIENCE;
        send_with_fds_until(&self.0.socket, &bytes, descriptors, until).map_err(|error| {
            self.hang_up();
            io::Error::other(error)
        })
    }

    /// This end of the conversation, for another process to go on with. What a
    /// [`Listener`] has read by then, heard or not, stays with it.
    pub fn share(&self) -> io::Result<UnixStream> {
        let _turn = self.turn();
        self.0.socket.try_clone()
    }

    /// Ends the conversation: the other end hears nothing more, and
    /// [`Listener::hear`] here ends too. A word that is being said is cut off.
    pub fn hang_up(&self) {
        let _ = self.0.socket.shutdown(std::net::Shutdown::Both);
    }

    fn turn(&self) -> MutexGuard<'_, ()> {
        self.0
            .turn
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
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
    let speaker = Speaker(Arc::new(Line {
        socket: socket.try_clone()?,
        turn: Mutex::new(()),
    }));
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
    /// Waits for the next word, until `deadline` where there is one. A word
    /// that has arrived is heard after it too.
    pub fn hear(&mut self, deadline: Option<Instant>) -> Heard {
        loop {
            if let Some((word, descriptors)) = self.next_word() {
                return Heard::Word(word, descriptors);
            }
            if self.ended {
                return Heard::End;
            }
            if self.read() {
                continue;
            }
            match crate::descriptor::wait_for_activity(self.socket.as_fd(), libc::POLLIN, deadline)
            {
                Ok(true) => {}
                Ok(false) => return Heard::Nothing,
                Err(error) => {
                    tracing::warn!(%error, "could not wait for a window's words");
                    self.ended = true;
                }
            }
        }
    }

    /// Like [`Self::hear`], but stops without reading more bytes from the
    /// socket once `stop` becomes readable or closed, returning
    /// [`Heard::Nothing`] after any already-buffered words are drained.
    pub fn hear_until_stopped(&mut self, stop: BorrowedFd<'_>, deadline: Option<Instant>) -> Heard {
        loop {
            if let Some((word, descriptors)) = self.next_word() {
                return Heard::Word(word, descriptors);
            }
            if self.ended {
                return Heard::End;
            }
            match crate::descriptor::wait_for_activity_or_stop(
                self.socket.as_fd(),
                libc::POLLIN,
                stop,
                deadline,
            ) {
                Ok(crate::descriptor::WaitActivity::Ready) => {
                    let _ = self.read();
                }
                Ok(
                    crate::descriptor::WaitActivity::Timeout
                    | crate::descriptor::WaitActivity::Stopped,
                ) => return Heard::Nothing,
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
            let mut line: Facts = match serde_json::from_slice(&line) {
                Ok(line) => line,
                Err(error) => {
                    tracing::warn!(%error, "skipped what a window said");
                    continue;
                }
            };
            // Also those of a word this end doesn't know, or the next word
            // would get them.
            let count = line
                .remove(DESCRIPTORS)
                .and_then(|count| usize::try_from(count.as_u64()?).ok())
                .unwrap_or(0)
                .min(self.descriptors.len());
            let descriptors = self.descriptors.drain(..count).collect();
            let ask = line.remove(ASK).and_then(|ask| ask.as_u64());
            let crashed = line.remove(CRASHED);
            let crashed = crashed.as_ref().and_then(Value::as_str);
            let word = line
                .into_iter()
                .find_map(|(name, value)| Word::read(&name, value, ask, crashed));
            if let Some(word) = word {
                return Some((word, descriptors));
            }
        }
        self.searched = self.unread.len();
        None
    }

    /// Takes in what has arrived, and whether anything had.
    fn read(&mut self) -> bool {
        let mut buffer = [0; 16 * 1024];
        let mut descriptors = Vec::new();
        let read = receive_now(&self.socket, &mut buffer, &mut descriptors, ANCILLARY_BYTES);
        self.descriptors.extend(descriptors);
        match read {
            Ok(None) => return false,
            Ok(Some(0)) => self.ended = true,
            Ok(Some(count)) => {
                let read = &buffer[..count];
                self.unread.extend_from_slice(read);
                // A word that has ended may have the next ones behind it.
                if self.unread.len() > MOST_BYTES && !read.contains(&b'\n') {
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
        true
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
    /// See [`AFTER_CRASH`].
    pub crashed: Option<String>,
}

impl Inherited {
    /// Takes what [`VARIABLE`], [`TRIED`] and [`AFTER_CRASH`] say, once:
    /// nothing this program starts sees them.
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
        let crashed = take(AFTER_CRASH);
        let (wayland, words) = take(VARIABLE).as_deref().map(numbers).unwrap_or_default();
        // A number that isn't a socket was meant for another program.
        let adopt = |number: Option<RawFd>| {
            number
                .filter(|&number| is_stream_socket(number))
                // SAFETY: whoever started this process opened it for it, and
                // the variable that names it is gone.
                .map(|number| unsafe { owned(number) })
        };
        Self {
            wayland: adopt(wayland),
            words: adopt(words).map(UnixStream::from),
            tried,
            crashed,
        }
    }

    /// Lets the program this process becomes with `command` take it instead.
    pub fn hand_on(self, command: &mut std::process::Command) {
        if let Some(tried) = self.tried {
            command.env(TRIED, tried.to_string());
        }
        if let Some(crashed) = self.crashed {
            command.env(AFTER_CRASH, crashed);
        }
        if self.wayland.is_some() || self.words.is_some() {
            pass(command, self.wayland, self.words.map(OwnedFd::from));
        }
    }
}

/// The two numbers of [`VARIABLE`], each of which may be missing.
fn numbers(value: &str) -> (Option<RawFd>, Option<RawFd>) {
    let mut numbers = value
        .split(',')
        .map(|number| number.parse().ok().filter(|&number: &RawFd| number > 2));
    let wayland = numbers.next().flatten();
    let words = numbers.next().flatten();
    // One descriptor can't have two owners.
    (wayland.filter(|_| wayland != words), words)
}

/// Whether `number` is an open stream socket. Its other end may be gone, with
/// words that arrived before.
fn is_stream_socket(number: RawFd) -> bool {
    let mut kind: libc::c_int = 0;
    let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `kind` and its length are writable for this call.
    let answer = unsafe {
        libc::getsockopt(
            number,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&raw mut kind).cast(),
            &mut length,
        )
    };
    answer == 0 && kind == libc::SOCK_STREAM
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
///
/// Start `command` once, as two programs would take each other's words, and
/// drop it then: as long as it lives the other end doesn't hear the program's
/// end.
pub fn inherit(command: &mut std::process::Command, words: UnixStream) {
    pass(command, None, Some(words.into()));
}

fn pass(command: &mut std::process::Command, wayland: Option<OwnedFd>, words: Option<OwnedFd>) {
    use std::os::{fd::AsRawFd as _, unix::process::CommandExt as _};

    let number = |fd: &Option<OwnedFd>| {
        fd.as_ref()
            .map_or_else(String::new, |fd| fd.as_raw_fd().to_string())
    };
    command.env(VARIABLE, format!("{},{}", number(&wayland), number(&words)));
    let owned = [wayland, words];
    // SAFETY: the hook only calls fcntl. The descriptors belong to `command`
    // from here on, which closes them when it is dropped.
    unsafe {
        command.pre_exec(move || {
            for fd in owned.iter().flatten() {
                if libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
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
            Word::Replace(
                Program {
                    program: "/versions/2/bin/cagents-ui".into(),
                    arguments: vec!["--window".into(), "primary".into(), "--take-over".into()],
                },
                None,
            ),
            Word::Withdraw,
            Word::Ready,
            Word::Cant("The settings can't be read".into()),
            Word::Show,
            Word::LetGo(None),
            Word::Gone(facts.clone()),
            Word::Again,
            Word::Yours(facts),
            Word::Yours(Facts::new()),
            Word::End,
            Word::Stay(None, None),
            Word::Leave,
            Word::Failed("No more memory".into()),
        ];
        let (here, there) = pair().unwrap();
        let (speaker, _) = on(here).unwrap();
        let (_, mut listener) = on(there).unwrap();
        for word in words {
            speaker.say(word.clone()).unwrap();
            // It has arrived, so no time is needed to hear it.
            assert!(
                matches!(listener.hear(Some(Instant::now())), Heard::Word(heard, _) if heard == word),
                "{word:?}"
            );
        }
        assert!(matches!(
            listener.hear(Some(Instant::now())),
            Heard::Nothing
        ));
    }

    /// The words of version 0.2.20, which every later version must read, and
    /// write for as long as a window of that version may be the other end.
    #[test]
    fn the_first_words_stay_as_they_are() {
        let (mut here, there) = pair().unwrap();
        let (_, mut listener) = on(there).unwrap();
        for (line, word) in [
            (
                r#"{"window":{"slot":"primary","arguments":["--window","primary"],"follows":41}}"#,
                Word::Window(Window {
                    slot: "primary".into(),
                    arguments: vec!["--window".into(), "primary".into()],
                    follows: Some(41),
                }),
            ),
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
                Word::Replace(
                    Program {
                        program: "/t/bin/cagents-ui".into(),
                        arguments: vec!["--take-over".into()],
                    },
                    None,
                ),
            ),
            (r#"{"withdraw":true}"#, Word::Withdraw),
            (r#"{"ready":true}"#, Word::Ready),
            (r#"{"cant":"No"}"#, Word::Cant("No".into())),
            (r#"{"show":true}"#, Word::Show),
            (r#"{"let_go":true}"#, Word::LetGo(None)),
            (r#"{"gone":{}}"#, Word::Gone(Facts::new())),
            (r#"{"again":true}"#, Word::Again),
            (r#"{"yours":{}}"#, Word::Yours(Facts::new())),
            (r#"{"end":true}"#, Word::End),
            (r#"{"stay":true}"#, Word::Stay(None, None)),
            (
                r#"{"replace":{"program":"/t/bin/cagents-ui","arguments":[]},"ask":3}"#,
                Word::Replace(
                    Program {
                        program: "/t/bin/cagents-ui".into(),
                        arguments: Vec::new(),
                    },
                    Some(3),
                ),
            ),
            (r#"{"let_go":true,"ask":3}"#, Word::LetGo(Some(3))),
            (r#"{"stay":true,"ask":3}"#, Word::Stay(Some(3), None)),
            (
                r#"{"stay":true,"ask":3,"crashed":"No"}"#,
                Word::Stay(Some(3), Some("No".into())),
            ),
            (r#"{"leave":true}"#, Word::Leave),
            (r#"{"failed":"No"}"#, Word::Failed("No".into())),
        ] {
            writeln!(here, "{line}").unwrap();
            assert_eq!(heard(&mut listener).0, word, "{line}");
            let object = |text: &[u8]| serde_json::from_slice::<Value>(text).unwrap();
            assert_eq!(object(&word.line(0).unwrap()), object(line.as_bytes()));
        }
        assert_eq!(
            serde_json::from_slice::<Value>(&Word::Ready.line(2).unwrap()).unwrap(),
            serde_json::json!({"ready": true, "descriptors": 2})
        );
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
                "{\"ask\":3}\n",
                "not JSON\n",
                "{\"show\":true,\"since\":12}\n",
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(heard(&mut listener).0, Word::Show);
        here.write_all(b"{\"stay\":true,\"ask\":\"another shape\"}\n")
            .unwrap();
        assert_eq!(heard(&mut listener).0, Word::Stay(None, None));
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
        first
            .set_read_timeout(Some(crate::test_timing::EVENTUALLY))
            .unwrap();
        let (mut second, second_end) = pair().unwrap();
        speaker.say(Word::Ready).unwrap();
        speaker
            .say_with(Word::Gone(Facts::new()), &[first_end.as_fd()])
            .unwrap();
        speaker
            .say_with(Word::Show, &[second_end.as_fd(), first_end.as_fd()])
            .unwrap();
        speaker.say(Word::Closing).unwrap();
        // Words that this version can't read had their own.
        for unknown in [
            &b"{\"dance\":true,\"descriptors\":1}\n"[..],
            b"{\"gone\":[\"another shape\"],\"descriptors\":1}\n",
        ] {
            let socket = speaker.share().unwrap();
            send_with_fds_until(&socket, unknown, &[first_end.as_fd()], soon().unwrap()).unwrap();
        }
        speaker.say_with(Word::End, &[second_end.as_fd()]).unwrap();
        drop((first_end, second_end));

        assert_eq!(heard(&mut listener).1.len(), 0);
        let (word, mut of_gone) = heard(&mut listener);
        assert_eq!(word, Word::Gone(Facts::new()));
        assert_eq!(of_gone.len(), 1);
        let (word, mut of_show) = heard(&mut listener);
        assert_eq!(word, Word::Show);
        assert_eq!(of_show.len(), 2);
        assert_eq!(heard(&mut listener).1.len(), 0);
        let (word, mut of_end) = heard(&mut listener);
        assert_eq!(word, Word::End);
        assert_eq!(of_end.len(), 1);

        UnixStream::from(of_gone.remove(0)).write_all(b"1").unwrap();
        UnixStream::from(of_show.remove(0)).write_all(b"2").unwrap();
        UnixStream::from(of_end.remove(0)).write_all(b"3").unwrap();
        let mut byte = [0];
        first.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"1");
        second.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"2");
        second.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"3");
        drop(of_show);
        // Nobody holds what came with the unknown words.
        assert_eq!(first.read(&mut byte).unwrap(), 0);
    }

    /// Half of a word would swallow the next one.
    #[test]
    fn a_word_that_nobody_reads_ends_the_conversation() {
        let (here, there) = pair().unwrap();
        let (speaker, _) = on(here).unwrap();
        let (_, mut listener) = on(there).unwrap();
        let facts = Facts::from_iter([("undo".to_owned(), "x".repeat(4 << 20).into())]);
        let says = speaker.clone();
        let saying = std::thread::spawn(move || says.say(Word::Gone(facts)));
        // It has begun once something is there to read.
        crate::descriptor::wait_for_activity(listener.socket.as_fd(), libc::POLLIN, soon())
            .unwrap();
        speaker.hang_up();
        assert!(saying.join().unwrap().is_err());
        assert!(speaker.say(Word::Closing).is_err());
        assert!(matches!(listener.hear(soon()), Heard::End));
    }

    #[test]
    fn a_word_that_is_too_large_is_refused_whole() {
        let (here, there) = pair().unwrap();
        let (speaker, _) = on(here).unwrap();
        let (_, mut listener) = on(there).unwrap();
        let facts = Facts::from_iter([("undo".to_owned(), "x".repeat(MOST_BYTES).into())]);
        assert!(speaker.say(Word::Gone(facts)).is_err());
        speaker.say(Word::Closing).unwrap();
        assert_eq!(heard(&mut listener).0, Word::Closing);
    }

    #[test]
    fn hanging_up_cuts_off_a_word_nobody_hears() {
        let (one, _other) = pair().unwrap();
        let (speaker, _) = on(one).unwrap();
        let stalled = speaker.clone();
        let facts = Facts::from_iter([("undo".to_owned(), "x".repeat(8 << 20).into())]);
        let says = std::thread::spawn(move || stalled.say(Word::Gone(facts)));
        // More than a socket takes, so it's still being said.
        while !says.is_finished() && speaker.0.turn.try_lock().is_ok() {
            std::thread::sleep(Duration::from_millis(1));
        }
        let since = Instant::now();
        speaker.hang_up();
        assert!(says.join().unwrap().is_err());
        assert!(since.elapsed() < PATIENCE);
    }

    #[test]
    fn a_word_as_large_as_may_be_doesnt_end_the_words() {
        let (one, other) = pair().unwrap();
        let (_, mut listener) = on(other).unwrap();
        let empty = Facts::from_iter([("undo".to_owned(), "".into())]);
        let most = MOST_BYTES - Word::Gone(empty).line(0).unwrap().len();
        let facts = Facts::from_iter([("undo".to_owned(), "x".repeat(most).into())]);
        let mut line = Word::Gone(facts.clone()).line(0).unwrap();
        assert_eq!(line.len(), MOST_BYTES);
        line.extend(Word::Ready.line(0).unwrap());
        let says = std::thread::spawn(move || {
            (&one).write_all(&line).unwrap();
            one
        });
        assert_eq!(heard(&mut listener).0, Word::Gone(facts));
        assert_eq!(heard(&mut listener).0, Word::Ready);
        let (speaker, _) = on(says.join().unwrap()).unwrap();
        speaker.say(Word::Show).unwrap();
        assert_eq!(heard(&mut listener).0, Word::Show);
    }

    #[test]
    fn the_variable_names_two_descriptors_or_one() {
        assert_eq!(numbers("6,7"), (Some(6), Some(7)));
        assert_eq!(numbers(",7"), (None, Some(7)));
        assert_eq!(numbers("6,"), (Some(6), None));
        assert_eq!(numbers("6,7,8,of a later version"), (Some(6), Some(7)));
        assert_eq!(numbers("7,7"), (None, Some(7)));
        assert_eq!(numbers("1,7"), (None, Some(7)));
        for damaged in ["", ",x", "-6,", "0,2"] {
            assert_eq!(numbers(damaged), (None, None), "{damaged:?}");
        }
    }

    #[test]
    fn only_an_open_stream_socket_is_adopted() {
        use std::os::fd::AsRawFd as _;

        let (here, there) = pair().unwrap();
        assert!(is_stream_socket(here.as_raw_fd()));
        // Words that arrived before the other end closed are still there.
        drop(there);
        assert!(is_stream_socket(here.as_raw_fd()));
        let file = std::fs::File::open("/dev/null").unwrap();
        assert!(!is_stream_socket(file.as_raw_fd()));
        assert!(!is_stream_socket(RawFd::MAX));
    }

    #[test]
    fn a_program_hands_on_what_it_got() {
        let (display, _compositor) = pair().unwrap();
        let (words, _host) = pair().unwrap();
        let mut command = std::process::Command::new("/bin/sh");
        command.args([
            "-c",
            &format!(
                "IFS=,; for fd in ${VARIABLE}; do test -e /dev/fd/$fd && printf 'open '; done; \
                 printf '%s %s' \"${TRIED}\" \"${AFTER_CRASH}\""
            ),
        ]);
        Inherited {
            wayland: Some(display.into()),
            words: Some(words),
            tried: Some(7),
            crashed: Some("it fell over".into()),
        }
        .hand_on(&mut command);
        let output = command.output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "open open 7 it fell over"
        );
    }

    #[test]
    fn a_program_inherits_its_end() {
        const CHILD: &str = "CAGENTS_TEST_WINDOW_WORDS";
        if std::env::var_os(CHILD).is_some() {
            // SAFETY: this process runs this test alone.
            let inherited = unsafe { Inherited::take() };
            assert!(inherited.wayland.is_none());
            assert!(std::env::var_os(VARIABLE).is_none());
            let words = inherited.words.unwrap();
            // SAFETY: fcntl takes scalar arguments.
            let flags =
                unsafe { libc::fcntl(std::os::fd::AsRawFd::as_raw_fd(&words), libc::F_GETFD) };
            assert_eq!(flags, libc::FD_CLOEXEC);
            let (speaker, mut listener) = on(words).unwrap();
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

    #[test]
    fn hear_until_stopped_leaves_unread_socket_bytes_for_another_reader() {
        let (host_end, guest_end) = pair().unwrap();
        let watcher_end = host_end.try_clone().unwrap();
        let (stop_read, stop_write) = crate::descriptor::pipe(true).unwrap();
        let (guest, _) = on(guest_end).unwrap();
        let (_, mut listener) = on(host_end).unwrap();
        let (_, mut watcher) = on(watcher_end).unwrap();

        // Once `stop_write` is closed, `hear_until_stopped` must not consume
        // bytes waiting in the kernel socket, leaving them intact for `watcher`.
        drop(stop_write);
        guest.say(Word::Show).unwrap();
        assert!(matches!(
            listener.hear_until_stopped(stop_read.as_fd(), None),
            Heard::Nothing
        ));
        assert_eq!(heard(&mut watcher).0, Word::Show);

        // Words already buffered in memory before stopping are still drained.
        let (host_end, guest_end) = pair().unwrap();
        let (stop_read, stop_write) = crate::descriptor::pipe(true).unwrap();
        let (guest, _) = on(guest_end).unwrap();
        let (_, mut listener) = on(host_end).unwrap();
        guest.say(Word::Ready).unwrap();
        guest.say(Word::Show).unwrap();
        // Wait for both lines to arrive in the socket before the first read.
        std::thread::sleep(Duration::from_millis(20));
        assert!(matches!(
            listener.hear_until_stopped(stop_read.as_fd(), soon()),
            Heard::Word(Word::Ready, _)
        ));
        drop(stop_write);
        assert!(matches!(
            listener.hear_until_stopped(stop_read.as_fd(), None),
            Heard::Word(Word::Show, _)
        ));
        assert!(matches!(
            listener.hear_until_stopped(stop_read.as_fd(), None),
            Heard::Nothing
        ));
    }
}

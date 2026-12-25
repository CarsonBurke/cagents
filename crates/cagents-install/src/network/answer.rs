//! The side that is asked.

use super::{
    Accepted, Answer, Ask, Failure, GO, HELLO, Hello, NAME, PREPARE, Preparing, Refused, SENTENCE,
    STATUS, Status, WATCH, is_release, later, reaches, read_lines,
};
use crate::{Error, Install, Result, State, Wanted};
use std::{
    io::{self, Read, Write},
    path::PathBuf,
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

/// How often somebody who watches is told what changed.
const LOOK: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 1000 });
/// How long somebody who watches hears nothing at most. It also has a
/// connection end that nobody is left on.
const SILENCE: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 60_000 });

/// The platform this program is built for, as its releases name it.
pub const TARGET: &str = if cfg!(target_os = "macos") {
    "aarch64-apple-darwin"
} else {
    "x86_64-unknown-linux-gnu"
};

/// This computer, as another one asks about it.
pub struct Here<'a> {
    /// The version of the program that answers.
    pub version: &'a str,
    pub install: Result<Install>,
    pub service: &'a dyn Service,
    /// Whether an agent asks, which has its own ways to another computer.
    pub agent: bool,
}

/// The service of this computer, asked in words that every version knows.
pub trait Service {
    /// Who runs, if anybody does.
    fn running(&self) -> Option<Running>;
    /// Has it look now what is offered and what is wanted here, and get that
    /// ready. It isn't told a version: one that was taken back must not get
    /// around because another computer still has it.
    fn look(&self) -> Result<(), Refused>;
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Running {
    /// [`Status::UNKNOWN`](super::Status::UNKNOWN) if it doesn't say.
    pub version: String,
    pub serving: bool,
    /// The folder of its version, if it has one.
    pub tree: Option<PathBuf>,
    pub preparing: Option<Preparing>,
    /// Why it doesn't go on by itself.
    pub trouble: Option<String>,
}

/// Answers every line of `input` until it ends or nobody reads the answers.
pub fn serve(
    input: impl Read + Send + 'static,
    mut output: impl Write,
    here: &Here,
) -> io::Result<()> {
    let (questions, asked) = mpsc::sync_channel(1);
    // Blocked in a read, it ends with the process.
    thread::Builder::new()
        .name("cagents-network-asked".into())
        .spawn(move || read_questions(input, |question| questions.send(question).is_ok()))?;
    let mut watched: Option<Answer> = None;
    let mut spoke = Instant::now();
    let mut say = |line: &str| {
        output.write_all(line.as_bytes())?;
        output.flush()
    };
    loop {
        let question = if watched.is_some() {
            asked.recv_timeout(LOOK)
        } else {
            asked.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        let answer = match question {
            Ok(question) => {
                let watching = matches!(&question, Ok(ask) if ask.ask == WATCH);
                let answer = match question {
                    Ok(ask) => answer_to(&ask, here),
                    Err(why) => refused(Refused::because(Refused::UNREADABLE, why)),
                };
                watched = (watching && answer.status.is_some()).then(|| answer.clone());
                answer
            }
            Err(RecvTimeoutError::Timeout) => {
                let answer = answer_to(&Ask::new(STATUS), here);
                if watched.as_ref() == Some(&answer) {
                    if spoke.elapsed() >= SILENCE {
                        say("\n")?;
                        spoke = Instant::now();
                    }
                    continue;
                }
                watched = Some(answer.clone());
                answer
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        say(&answer.line())?;
        spoke = Instant::now();
    }
}

/// Passes on each question until `pass` has had enough or there are no more.
fn read_questions(input: impl Read, mut pass: impl FnMut(Result<Ask, String>) -> bool) {
    read_lines(input, |line| {
        pass(match line {
            Some(line) => serde_json::from_slice(line)
                .map_err(|error| format!("The question could not be read: {error}")),
            None => Err("The question is too long or was cut short".into()),
        })
    });
}

fn refused(refused: Refused) -> Answer {
    Answer {
        refused: Some(Refused {
            why: plain(&refused.why, SENTENCE),
            ..refused
        }),
        ..Answer::default()
    }
}

/// The answer to one question.
pub fn answer_to(ask: &Ask, here: &Here) -> Answer {
    let none = Answer::default();
    if here.agent {
        return refused(Refused::because(
            Refused::CALLER,
            "This answers other computers. Run `cagents update` to update this one",
        ));
    }
    match ask.ask.as_str() {
        HELLO => Answer {
            hello: Some(Hello {
                version: here.version.into(),
                target: TARGET.into(),
                asks: [HELLO, STATUS, PREPARE, GO, WATCH]
                    .map(str::to_owned)
                    .into(),
            }),
            ..none
        },
        STATUS | WATCH => Answer {
            status: Some(status(here)),
            ..none
        },
        PREPARE => match prepare(ask, here) {
            Ok(()) => Answer {
                prepare: Some(Accepted { accepted: true }),
                ..none
            },
            Err(why) => refused(why),
        },
        GO => match go(ask, here) {
            Ok(()) => Answer {
                go: Some(Accepted { accepted: true }),
                ..none
            },
            Err(why) => refused(why),
        },
        word => Answer {
            unsupported: Some(plain(word, NAME)),
            ..none
        },
    }
}

/// The first `most` letters of `words`, fit to be kept, sent and shown.
pub fn plain(words: &str, most: usize) -> String {
    let words = words.chars().filter(|letter| !letter.is_control());
    words.take(most).collect()
}

fn sentence(words: String) -> String {
    plain(&words, SENTENCE)
}

fn cant(error: &Error) -> String {
    match error {
        Error::NotInstalled => {
            "It was built from source or belongs to a system package, which updates it".into()
        }
        error => format!("Its installation can't be read: {error}"),
    }
}

fn status(here: &Here) -> Status {
    let running = here.service.running();
    let mut status = Status {
        serving: running.as_ref().is_some_and(|it| it.serving),
        running: running.as_ref().map(|it| it.version.clone()),
        ..Status::default()
    };
    let install = match &here.install {
        Ok(install) => install,
        Err(error) => {
            status.cant = Some(sentence(cant(error)));
            return status;
        }
    };
    match install.current() {
        Ok(current) => status.selected = Some(current.version().to_owned()),
        Err(error) => status.cant = Some(sentence(cant(&error))),
    }
    let running = running.unwrap_or_default();
    status.trouble = running.trouble.map(sentence);
    status.preparing = running.preparing.map(|it| Preparing {
        why: it.why.map(sentence),
        ..it
    });
    // For its first minute the version that runs is still the next one.
    status.ready = install
        .next()
        .ok()
        .flatten()
        .filter(|next| running.tree.as_deref() != Some(next.root()))
        .map(|next| next.version().to_owned());
    let state = install.state();
    let now = crate::state::now().as_secs();
    status.wanted = state.wanted.map(|wanted| wanted.version);
    status.presses = state.presses;
    status.failed = state
        .failed
        .into_iter()
        .filter(|failed| failed.is_active(now))
        .map(|failed| Failure {
            version: failed.version,
            reason: sentence(failed.reason),
        })
        .collect();
    status.withdrawn = state.withdrawn.into_iter().map(|it| it.version).collect();
    status
}

fn installed<'a>(here: &'a Here) -> Result<&'a Install, Refused> {
    let install = here.install.as_ref();
    install.map_err(|error| Refused::because(Refused::CANT, cant(error)))
}

/// The release that `ask` names.
fn release(ask: &Ask) -> Result<&str, Refused> {
    let version = ask.version.as_deref().filter(|version| is_release(version));
    version.ok_or_else(|| unreadable("The question names no released version"))
}

/// Whether everything here starts `version` or a later one already.
fn has(install: &Install, version: &str) -> bool {
    let current = install.current();
    current.is_ok_and(|current| reaches(current.version(), version))
}

fn unreadable(why: &str) -> Refused {
    Refused::because(Refused::UNREADABLE, why)
}

fn not_withdrawn(state: &State, version: &str) -> Result<(), Refused> {
    match state.withdrawn.iter().find(|it| it.version == version) {
        Some(it) => Err(Refused::because(Refused::WITHDRAWN, &it.reason)),
        None => Ok(()),
    }
}

fn prepare(ask: &Ask, here: &Here) -> Result<(), Refused> {
    let install = installed(here)?;
    if ask.version.is_some() {
        let version = release(ask)?;
        let next = install.next().ok().flatten();
        let ready = next.is_some_and(|next| reaches(next.version(), version));
        if ready || has(install, version) {
            return Ok(());
        }
        not_withdrawn(&install.state(), version)?;
    }
    here.service.look()
}

fn go(ask: &Ask, here: &Here) -> Result<(), Refused> {
    let name = |name: &Option<String>| {
        let name = name.as_deref().map(|name| plain(name, NAME));
        name.filter(|name| !name.is_empty())
    };
    // Without its name, one that failed would be tried again and again.
    let press = name(&ask.press);
    let press = press.ok_or_else(|| unreadable("The question doesn't say which press it is"))?;
    let install = installed(here)?;
    let wanted = Wanted {
        version: release(ask)?.to_owned(),
        by: name(&ask.by),
        ..Wanted::default()
    };
    let ago = ask.ago.map(Duration::from_secs);
    let mut outcome = Ok(false);
    install
        .lock()
        .and_then(|lock| {
            install.update_state(&lock, |state| {
                let has = has(install, &wanted.version);
                outcome = hear(state, wanted, press, ago, has);
            })
        })
        .map_err(|error| Refused {
            why: error.to_string(),
            retry: true,
            reason: None,
        })?;
    if outcome? {
        // It would find out by itself, only later. One that isn't there reads
        // what is wanted when it starts.
        let _ = here.service.look();
    }
    Ok(())
}

/// Takes in that `press` was for the version `wanted`, which this computer may
/// have already, and how long `ago` it was. Returns whether there is anything
/// to do for it.
fn hear(
    state: &mut State,
    wanted: Wanted,
    press: String,
    ago: Option<Duration>,
    has: bool,
) -> Result<bool, Refused> {
    let version = wanted.version.as_str();
    if has {
        // It had its outcome, which somebody may go back from.
        state.count(press);
        return Ok(false);
    }
    not_withdrawn(state, version)?;
    let now = state.wanted.as_ref().map(|now| now.version.as_str());
    let now = now.filter(|now| not_withdrawn(state, now).is_ok());
    if now.is_some_and(|now| later(now, version)) {
        return Ok(true);
    }
    let waits = now == Some(version);
    if ago.is_some_and(|ago| failed_since(state, version, ago)) {
        // It was on its way when somebody here went back, or saw that version
        // fail. That is its outcome, too.
        state.count(press.clone());
    }
    if !state.presses.contains(&press) {
        state.want(Wanted {
            press: Some(press),
            ..wanted
        });
        return Ok(true);
    }
    // One that didn't work may be tried again after a while.
    if waits {
        return Ok(true);
    }
    Err(match state.failed.iter().find(|it| it.version == version) {
        Some(failed) => Refused::because(Refused::FAILED, &failed.reason),
        None => Refused::because(
            Refused::OVER,
            format!("cagents {version} isn't wanted there any more"),
        ),
    })
}

/// Whether `version` turned out not to be used here less than `ago`. A failure
/// from the future was written while the clock was wrong, and says nothing.
fn failed_since(state: &State, version: &str, ago: Duration) -> bool {
    let now = crate::state::now();
    let since = now.saturating_sub(ago).as_secs();
    state.failed.iter().any(|it| {
        it.version == version && it.retry.is_none() && it.at > since && it.at <= now.as_secs()
    })
}

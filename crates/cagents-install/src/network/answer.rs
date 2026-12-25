//! The side that is asked.

use super::{
    Accepted, Answer, Ask, Failure, GO, HELLO, Hello, PREPARE, Refused, STATUS, Status, WATCH,
    is_release, later, line, reaches,
};
use crate::{Error, Install, Prepare, Result, State, Tree, state::now};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    path::PathBuf,
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::Duration,
};

/// The longest question read.
const LONGEST: u64 = 64 * 1024;
/// How often somebody who watches is told what changed.
const LOOK: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 1000 });
/// The longest name or word from another computer that is kept.
const WORD: usize = 100;

/// The platform this program is built for, as its releases name it.
const TARGET: &str = if cfg!(target_os = "macos") {
    "aarch64-apple-darwin"
} else {
    "x86_64-unknown-linux-gnu"
};

/// This computer, as another one asks about it.
pub struct Here<'a> {
    /// The version of the program that answers.
    pub version: &'a str,
    pub install: Result<Install>,
    /// Asks the service who it is.
    pub service: &'a dyn Fn() -> Option<Service>,
    /// Whether an agent asks, which has its own ways to another computer.
    pub agent: bool,
}

/// The service that runs here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Service {
    /// Not a version if it doesn't say.
    pub version: String,
    pub serving: bool,
    /// The folder of its version, if it has one.
    pub tree: Option<PathBuf>,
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
                    continue;
                }
                watched = Some(answer.clone());
                answer
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        output.write_all(line(&answer).as_bytes())?;
        output.flush()?;
    }
}

/// Passes on each line until `pass` has had enough or there are no more.
fn read_questions(input: impl Read, mut pass: impl FnMut(Result<Ask, String>) -> bool) {
    let mut input = BufReader::new(input);
    loop {
        let mut question = Vec::new();
        match (&mut input).take(LONGEST).read_until(b'\n', &mut question) {
            Ok(0) | Err(_) => return,
            Ok(_) if question.ends_with(b"\n") => {}
            // Where the next one begins is anyone's guess.
            Ok(_) => {
                pass(Err("The question is too long or was cut short".into()));
                return;
            }
        }
        if question.trim_ascii().is_empty() {
            continue;
        }
        let question = serde_json::from_slice(&question)
            .map_err(|error| format!("The question could not be read: {error}"));
        if !pass(question) {
            return;
        }
    }
}

fn refused(refused: Refused) -> Answer {
    Answer {
        refused: Some(refused),
        ..Answer::default()
    }
}

/// The answer to one question.
pub fn answer_to(ask: &Ask, here: &Here) -> Answer {
    let none = Answer::default();
    if here.agent {
        return refused(Refused::because(
            Refused::CALLER,
            "An agent's own programs can't ask for this; use the cagents command",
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
        word @ (PREPARE | GO) => {
            let change = if word == GO { go } else { prepare };
            let accepted = match remember(ask, here, change) {
                Ok(()) => Some(Accepted { accepted: true }),
                Err(why) => return refused(why),
            };
            if word == GO {
                Answer {
                    go: accepted,
                    ..none
                }
            } else {
                Answer {
                    prepare: accepted,
                    ..none
                }
            }
        }
        word => Answer {
            unsupported: Some(plain(word)),
            ..none
        },
    }
}

/// What another computer says about itself, fit to be kept and shown.
fn plain(words: &str) -> String {
    let words = words.chars().filter(|letter| !letter.is_control());
    words.take(WORD).collect()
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
    let service = (here.service)();
    let mut status = Status {
        serving: service.as_ref().is_some_and(|service| service.serving),
        running: service.as_ref().map(|service| service.version.clone()),
        ..Status::default()
    };
    let install = match &here.install {
        Ok(install) => install,
        Err(error) => {
            status.cant = Some(cant(error));
            return status;
        }
    };
    match install.current() {
        Ok(current) => status.selected = Some(current.version().to_owned()),
        Err(error) => status.trouble = Some(cant(&error)),
    }
    // For its first minute the version that runs is still the next one.
    let tree = service.and_then(|service| service.tree);
    status.ready = install
        .next()
        .ok()
        .flatten()
        .filter(|next| tree.as_deref() != Some(next.root()))
        .map(|next| next.version().to_owned());
    let state = install.state();
    if status.trouble.is_none() && to_prepare(install, &state) {
        status.trouble = trouble(&state);
    }
    if let Some(wanted) = state.wanted {
        status.wanted = Some(wanted.version);
        status.press = wanted.press;
    }
    status.failed = state
        .failed
        .into_iter()
        .map(|failed| Failure {
            version: failed.version,
            reason: failed.reason,
            press: failed.press,
        })
        .collect();
    status.withdrawn = state.withdrawn.into_iter().map(|it| it.version).collect();
    status
}

/// Whether another computer waits for this one to get a version ready, and it
/// neither has it nor can go on to it.
pub fn to_prepare(install: &Install, state: &State) -> bool {
    let has = |tree: Option<Tree>, version: &str| {
        tree.is_some_and(|tree| reaches(tree.version(), version))
    };
    state.prepare.as_ref().is_some_and(|asked| {
        !has(install.current().ok(), &asked.version)
            && !has(install.next().ok().flatten(), &asked.version)
    })
}

/// What the last look since it was asked for a version found in its way.
fn trouble(state: &State) -> Option<String> {
    let (asked, looked) = (state.prepare.as_ref()?, state.checked.as_ref()?);
    looked.error.clone().filter(|_| looked.at >= asked.at)
}

/// Remembers what was asked for with `change`, unless this computer won't do
/// it.
fn remember(
    ask: &Ask,
    here: &Here,
    change: fn(&mut State, &str, &Ask) -> Result<(), Refused>,
) -> Result<(), Refused> {
    let install = match &here.install {
        Ok(install) => install,
        Err(error) => return Err(Refused::because(Refused::CANT, cant(error))),
    };
    let version = ask.version.as_deref().filter(|version| is_release(version));
    let version = version.ok_or_else(|| {
        Refused::because(
            Refused::UNREADABLE,
            "The question names no released version",
        )
    })?;
    // Whoever has it already has nothing to remember.
    if install
        .current()
        .is_ok_and(|current| reaches(current.version(), version))
    {
        return Ok(());
    }
    let mut remembered = Ok(());
    install
        .lock()
        .and_then(|lock| {
            install.update_state(&lock, |state| {
                let withdrawn = state.withdrawn.iter().find(|it| it.version == version);
                remembered = match withdrawn {
                    Some(it) => Err(Refused::because(Refused::WITHDRAWN, &it.reason)),
                    None => change(state, version, ask),
                };
            })
        })
        .map_err(|error| Refused {
            why: error.to_string(),
            retry: true,
            reason: None,
        })?;
    remembered
}

fn go(state: &mut State, version: &str, ask: &Ask) -> Result<(), Refused> {
    let press = ask.press.as_deref().map(plain);
    let same = |other: &Option<String>| press.is_some() && *other == press;
    let mut failed = state.failed.iter();
    if let Some(failed) = failed.find(|it| it.version == version && same(&it.press)) {
        return Err(Refused::because(Refused::FAILED, &failed.reason));
    }
    if let Some(wanted) = &state.wanted
        && (later(&wanted.version, version) || (wanted.version == version && same(&wanted.press)))
    {
        return Ok(());
    }
    state.want(version, ask.by.as_deref().map(plain));
    if let Some(wanted) = &mut state.wanted {
        wanted.press = press;
    }
    Ok(())
}

fn prepare(state: &mut State, version: &str, _: &Ask) -> Result<(), Refused> {
    // Asked again after a look that found it couldn't, it looks again.
    let asked = state.prepare.as_ref();
    let asked = asked.is_some_and(|asked| reaches(&asked.version, version));
    if !asked || trouble(state).is_some() {
        state.prepare = Some(Prepare {
            version: version.to_owned(),
            at: now().as_secs(),
        });
    }
    Ok(())
}

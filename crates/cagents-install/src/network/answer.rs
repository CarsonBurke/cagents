//! The side that is asked.

use super::{
    Accepted, Answer, Ask, Failure, GO, HELLO, Hello, PREPARE, Preparing, Refused, STATUS, Status,
    WATCH, is_release, later, reaches,
};
use crate::{Error, Install, Result, State, Wanted};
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
    /// No version if it doesn't say.
    pub version: String,
    pub serving: bool,
    /// The folder of its version, if it has one.
    pub tree: Option<PathBuf>,
    pub preparing: Option<Preparing>,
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
        output.write_all(answer.line().as_bytes())?;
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
    let running = here.service.running();
    let mut status = Status {
        serving: running.as_ref().is_some_and(|it| it.serving),
        running: running.as_ref().map(|it| it.version.clone()),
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
        Err(error) => status.cant = Some(cant(&error)),
    }
    let (tree, preparing) = running.map_or((None, None), |it| (it.tree, it.preparing));
    status.preparing = preparing;
    // For its first minute the version that runs is still the next one.
    status.ready = install
        .next()
        .ok()
        .flatten()
        .filter(|next| tree.as_deref() != Some(next.root()))
        .map(|next| next.version().to_owned());
    let state = install.state();
    status.wanted = state.wanted.map(|wanted| wanted.version);
    status.presses = state.presses;
    status.failed = state
        .failed
        .into_iter()
        .map(|failed| Failure {
            version: failed.version,
            reason: failed.reason,
        })
        .collect();
    status.withdrawn = state.withdrawn.into_iter().map(|it| it.version).collect();
    status
}

/// The release that `ask` names, and the installation that is to have it.
/// None if that one has it already.
fn release<'a>(ask: &'a Ask, here: &'a Here) -> Result<Option<(&'a str, &'a Install)>, Refused> {
    let install = match &here.install {
        Ok(install) => install,
        Err(error) => return Err(Refused::because(Refused::CANT, cant(error))),
    };
    let version = ask.version.as_deref().filter(|version| is_release(version));
    let version = version.ok_or_else(|| unreadable("The question names no released version"))?;
    let current = install.current();
    let has = current.is_ok_and(|current| reaches(current.version(), version));
    Ok((!has).then_some((version, install)))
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
    let Some((version, install)) = release(ask, here)? else {
        return Ok(());
    };
    let next = install.next().ok().flatten();
    if next.is_some_and(|next| reaches(next.version(), version)) {
        return Ok(());
    }
    not_withdrawn(&install.state(), version)?;
    here.service.look()
}

fn go(ask: &Ask, here: &Here) -> Result<(), Refused> {
    let press = ask.press.as_deref().map(plain);
    // Without its name, one that failed would be tried again and again.
    let press = press.filter(|press| !press.is_empty());
    let press = press.ok_or_else(|| unreadable("The question doesn't say which press it is"))?;
    let Some((version, install)) = release(ask, here)? else {
        return Ok(());
    };
    let mut outcome = Ok(());
    let want = |state: &mut State| {
        outcome = not_withdrawn(state, version).and_then(|()| {
            let wanted = state.wanted.as_ref();
            if wanted.is_some_and(|wanted| later(&wanted.version, version)) {
                return Ok(());
            }
            state.want(Wanted {
                version: version.to_owned(),
                by: ask.by.as_deref().map(plain),
                press: Some(press),
            });
            // Unless that press was counted already, this is forgotten now.
            match state.failed.iter().find(|it| it.version == version) {
                Some(failed) => Err(Refused::because(Refused::FAILED, &failed.reason)),
                None => Ok(()),
            }
        });
    };
    install
        .lock()
        .and_then(|lock| install.update_state(&lock, want))
        .map_err(|error| Refused {
            why: error.to_string(),
            retry: true,
            reason: None,
        })?;
    if outcome.is_ok() {
        // It would find out by itself, only later. One that isn't there reads
        // what is wanted when it starts.
        let _ = here.service.look();
    }
    outcome
}

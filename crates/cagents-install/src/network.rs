//! What computers say to each other about updating cagents, whatever versions
//! they run: `ssh HOST cagents network`.
//!
//! The command reads one JSON object per line and answers with one, for as
//! long as the connection lasts. It answers from the installation's files and
//! from what the service there says about itself, so it works while that is
//! off, being replaced or of another version. It starts nothing. The service
//! looks for a version when it is told to, and brings itself to the one that
//! [`State::wanted`](crate::State::wanted) names, which is all that is written
//! here.
//!
//! Nobody sends a program or an address. Every computer finds a version,
//! verifies and tries it itself, so the worst a hostile one can do to another
//! is to ask it for a genuine release early.
//!
//! What was released stays readable for good, so every field is optional,
//! unknown fields are ignored, words are plain text rather than enums, and a
//! field is only ever added. A field with nothing to say is left out, as `null`
//! makes an earlier release fail to read the whole line. And since that release
//! does what it was asked without what it doesn't know, whatever limits or
//! delays a question needs a word of its own. `tests` holds what each release
//! says.
//!
//! No line is longer than 64 KiB, its end included. A longer one ends the
//! conversation, so names are cut to [`NAME`] letters and sentences to
//! [`SENTENCE`], neither with any control characters. Empty lines say nothing.

mod answer;
mod plan;
mod talk;

pub use answer::{Here, Running, Service, TARGET, answer_to, plain, serve};
pub use plan::{
    Own, Step, aims, aims_for, computer, follows, forget, is_stale, is_told, own, pause, press,
    stands,
};
pub use talk::{Standing, Talk, Turn};

use semver::Version;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read};

/// The longest line read.
const LONGEST: u64 = 64 * 1024;

/// The longest name of a computer, a press or a question that is taken in.
pub const NAME: usize = 100;
/// The longest sentence for a person that is sent.
pub const SENTENCE: usize = 300;

pub const HELLO: &str = "hello";
pub const STATUS: &str = "status";
pub const PREPARE: &str = "prepare";
pub const GO: &str = "go";
pub const WATCH: &str = "watch";

/// One question. A computer that doesn't know the word says so, with
/// [`Answer::unsupported`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ask {
    pub ask: String,
    /// With [`GO`]: the release that is meant. With [`PREPARE`] too, where it
    /// can be left out for the newest one offered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// With [`GO`]: which press of a button it is, a name nobody gave another
    /// one, no longer than [`NAME`]. Hearing of the same one again is no new
    /// wish.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub press: Option<String>,
    /// With [`GO`]: the name of the computer it was pressed on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// With [`GO`]: how many seconds ago that was. Somebody who went back from
    /// the version since then has the last word.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ago: Option<u64>,
}

impl Ask {
    pub fn new(word: &str) -> Self {
        Self {
            ask: word.to_owned(),
            ..Self::default()
        }
    }

    /// As it goes over the connection.
    pub fn line(&self) -> String {
        line(self)
    }
}

/// Exactly one field is set, named for the question it answers, or saying why
/// there is no answer. To [`WATCH`] it is `status`, and again whenever that
/// changes, until the next question. While nothing does, an empty line every
/// minute says that somebody is still there.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Answer {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hello: Option<Hello>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prepare: Option<Accepted>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub go: Option<Accepted>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<Refused>,
    /// The word that was asked, which this computer doesn't know.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unsupported: Option<String>,
}

impl Answer {
    /// What a line says. Nothing for one that is no answer, as a greeting that
    /// the login shell prints.
    pub fn read(line: &str) -> Option<Self> {
        let answer = serde_json::from_str::<Self>(line).ok()?;
        (answer != Self::default()).then_some(answer)
    }

    /// As it goes over the connection.
    pub fn line(&self) -> String {
        line(self)
    }
}

/// Passes on each answer in `input` until `pass` has had enough or there are
/// no more.
pub fn read_answers(input: impl Read, mut pass: impl FnMut(Answer) -> bool) {
    read_lines(input, |line| {
        line.is_some_and(|line| {
            let answer = std::str::from_utf8(line).ok().and_then(Answer::read);
            answer.is_none_or(&mut pass)
        })
    });
}

/// Passes on each line that says something, until `pass` has had enough or
/// there are no more. The last one is none if it is too long or was cut short,
/// as where the next one begins is then anyone's guess.
fn read_lines(input: impl Read, mut pass: impl FnMut(Option<&[u8]>) -> bool) {
    let mut input = BufReader::new(input);
    let mut line = Vec::new();
    loop {
        line.clear();
        match (&mut input).take(LONGEST).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) if !line.ends_with(b"\n") => {
                pass(None);
                return;
            }
            Ok(_) if line.trim_ascii().is_empty() => {}
            Ok(_) => {
                if !pass(Some(&line)) {
                    return;
                }
            }
        }
    }
}

fn line<T: Serialize>(words: &T) -> String {
    let mut line = serde_json::to_string(words).expect("plain fields are JSON");
    line.push('\n');
    line
}

/// Which program answers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Hello {
    pub version: String,
    /// The platform its releases are built for.
    pub target: String,
    /// What it can be asked.
    pub asks: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Status {
    /// The version of the service. Absent where none runs, and
    /// [`Status::UNKNOWN`] for one that doesn't say: it is from before 0.2.20,
    /// just being replaced, or too busy to answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub running: Option<String>,
    /// Whether that service answers ordinary requests.
    pub serving: bool,
    /// The version that worked there for a while and that everything starts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected: Option<String>,
    /// The version it can go on to at once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ready: Option<String>,
    /// How far it is with getting one ready; absent when it isn't at it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preparing: Option<Preparing>,
    /// The version it is to bring itself to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wanted: Option<String>,
    /// Why the service doesn't go on by itself, in one sentence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trouble: Option<String>,
    /// The last presses it heard of. One that is here while its version is
    /// neither wanted nor running has had its outcome. One that gave way to a
    /// later version isn't here, so that it counts once that one is over.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub presses: Vec<String>,
    /// Versions that did not work there, or that somebody went back from.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<Failure>,
    /// Versions it knows their publisher took back.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub withdrawn: Vec<String>,
    /// Why this computer never updates itself, in one sentence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cant: Option<String>,
}

impl Status {
    pub const UNKNOWN: &str = "unknown";
}

/// The words are those its service uses for itself.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preparing {
    /// `looking`, `fetching`, `verifying`, `trying`, or one of the words
    /// below. A reader takes one it doesn't know for one that goes on.
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Of `size` bytes that have to be fetched.
    #[serde(skip_serializing_if = "is_zero")]
    pub received: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub size: u64,
    /// Why it doesn't go on, in one sentence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

impl Preparing {
    /// It goes on by itself once there is a network.
    pub const OFFLINE: &str = "offline";
    pub const FAILED: &str = "failed";
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// A version that did not work there, or that somebody went back from.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Failure {
    pub version: String,
    /// One sentence for a person.
    pub reason: String,
}

/// It was understood and begins. How it goes is in [`Status`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Accepted {
    pub accepted: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Refused {
    /// One sentence for a person.
    pub why: String,
    /// Whether asking again later can succeed with nothing else changed.
    pub retry: bool,
    /// One of the words below, where a program can do better than show `why`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Refused {
    /// This computer never updates itself.
    pub const CANT: &str = "cant";
    /// That version was tried for this press and did not work here.
    pub const FAILED: &str = "failed";
    /// That press was heard before, and its version isn't wanted here any more.
    pub const OVER: &str = "over";
    /// Its publisher took that version back.
    pub const WITHDRAWN: &str = "withdrawn";
    /// Whoever asks may not, however often.
    pub const CALLER: &str = "caller";
    /// The question can't be read.
    pub const UNREADABLE: &str = "unreadable";

    pub fn because(reason: &str, why: impl Into<String>) -> Self {
        Self {
            why: why.into(),
            retry: false,
            reason: Some(reason.to_owned()),
        }
    }
}

/// Whether `version` is later than `than`. One that is built from source
/// counts as the release it was built from, and what is no version is never
/// later.
pub fn later(version: &str, than: &str) -> bool {
    let (Ok(version), Ok(than)) = (Version::parse(version), Version::parse(than)) else {
        return false;
    };
    version.cmp_precedence(&than).is_gt()
}

/// Whether `version` is `than` or later.
fn reaches(version: &str, than: &str) -> bool {
    Version::parse(version).is_ok() && Version::parse(than).is_ok() && !later(than, version)
}

/// Whether `version` names a release that everybody can get, which one built
/// from source is not.
fn is_release(version: &str) -> bool {
    Version::parse(version).is_ok_and(|version| version.build.is_empty())
}

#[cfg(test)]
mod plan_tests;
#[cfg(test)]
mod talk_tests;
#[cfg(test)]
mod tests;

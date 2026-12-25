//! The side that asks: what a press on this computer means for the others, and
//! when this computer goes on by itself.

use super::{Status, is_release, later, reaches};
use crate::{Install, Result, State, Tree};
use serde::{Deserialize, Serialize};

/// The version that every linked computer is to have.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub version: String,
    /// The press that asked for it. Nobody has pressed yet while the others
    /// only get ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub press: Option<String>,
}

/// How far a linked computer is, as a person is told.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Computer {
    pub name: String,
    /// One of the words below. A reader that doesn't know it shows `says`.
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// A sentence that a person should read, complete by itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub says: Option<String>,
}

impl Computer {
    pub const READY: &str = "ready";
    pub const PREPARING: &str = "preparing";
    pub const UPDATED: &str = "updated";
    pub const UPDATING: &str = "updating";
    /// It doesn't answer, and is asked again.
    pub const ASLEEP: &str = "asleep";
    /// Its cagents is from before all this.
    pub const OLDER: &str = "older";
    /// The version did not work there, so it runs what it ran before.
    pub const WENT_BACK: &str = "went_back";
    pub const CANT: &str = "cant";
    /// The person doesn't want the two updated together.
    pub const APART: &str = "apart";
}

/// What to say to a computer next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Prepare,
    Go,
    /// It is at it. Its next word tells.
    Wait,
    /// There is nothing more to ask of it for this target.
    Done,
}

/// Where a computer that says `status` stands, and what it has to be told so
/// that it reaches `target`.
pub fn stands(status: &Status, target: &Target) -> (Step, &'static str, Option<String>) {
    let version = target.version.as_str();
    let has = |it: &Option<String>| it.as_deref().is_some_and(|it| reaches(it, version));
    // One without a service is what it starts next.
    let runs = match &status.running {
        Some(_) => has(&status.running) && status.serving,
        None => has(&status.selected),
    };
    if runs {
        return (Step::Done, Computer::UPDATED, None);
    }
    if let Some(cant) = &status.cant {
        return (Step::Done, Computer::CANT, Some(cant.clone()));
    }
    if status.withdrawn.iter().any(|it| it == version) {
        let says = format!("{version} was taken back");
        return (Step::Done, Computer::CANT, Some(says));
    }
    let Some(press) = &target.press else {
        return if has(&status.ready) || has(&status.running) {
            (Step::Done, Computer::READY, None)
        } else if let Some(trouble) = &status.trouble {
            (Step::Prepare, Computer::CANT, Some(trouble.clone()))
        } else {
            (Step::Prepare, Computer::PREPARING, None)
        };
    };
    let ours = |it: &Option<String>| it.as_ref() == Some(press);
    let mut failed = status.failed.iter();
    if let Some(failed) = failed.find(|it| it.version == version && ours(&it.press)) {
        let says = format!("{version} did not work there: {}", failed.reason);
        return (Step::Done, Computer::WENT_BACK, Some(says));
    }
    // It may want a later one meanwhile, which it was asked for elsewhere.
    let step = if has(&status.wanted)
        && (ours(&status.press) || status.wanted.as_deref() != Some(version))
    {
        Step::Wait
    } else {
        Step::Go
    };
    if has(&status.ready) || has(&status.running) {
        (step, Computer::UPDATING, None)
    } else {
        // It goes on once it is ready, which may take until its disk has room.
        (step, Computer::PREPARING, status.trouble.clone())
    }
}

/// The version of a linked computer that this one goes on to without being
/// told: a later one that has proven itself there and hasn't failed here.
pub fn follows(running: &str, state: &State, there: &Status) -> Option<String> {
    let version = there.running.as_deref()?;
    let proven = there.serving && there.selected.as_deref() == Some(version);
    let refused = state.failed.iter().any(|it| it.version == version)
        || state.withdrawn.iter().any(|it| it.version == version)
        || there.withdrawn.iter().any(|it| it == version);
    let asked = state.wanted.as_ref();
    let asked = asked.is_some_and(|wanted| reaches(&wanted.version, version));
    (proven && !refused && !asked && is_release(version) && later(version, running))
        .then(|| version.to_owned())
}

/// The version that the service `running` is to replace itself with now:
/// somebody wants it, or an earlier one, and it is ready.
pub fn due(install: &Install, running: &Tree) -> Result<Option<Tree>> {
    let Some(wanted) = install.state().wanted else {
        return Ok(None);
    };
    // In its first minute it may still have to go back.
    if reaches(running.version(), &wanted.version) || install.current()?.name() != running.name() {
        return Ok(None);
    }
    Ok(install
        .next()?
        .filter(|next| next.name() != running.name() && reaches(next.version(), &wanted.version)))
}

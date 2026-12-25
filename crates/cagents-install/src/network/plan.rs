//! The side that asks: what a press on this computer means for the others, and
//! when this computer goes on by itself.

use super::{Preparing, Status, is_release, later, reaches};
use crate::{Install, Result, State, Tree, state::now};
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
    /// The version was tried there and did not work, so it runs what it ran
    /// before.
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
    let selected = has(&status.selected);
    // One without a service is what it starts next.
    let runs = match &status.running {
        Some(_) => has(&status.running) && status.serving,
        None => selected,
    };
    if runs {
        // In its first minute it may still go back.
        let step = if selected { Step::Done } else { Step::Wait };
        return (step, Computer::UPDATED, None);
    }
    if let Some(cant) = &status.cant {
        return (Step::Done, Computer::CANT, Some(cant.clone()));
    }
    if status.withdrawn.iter().any(|it| it == version) {
        let says = format!("{version} was taken back");
        return (Step::Done, Computer::CANT, Some(says));
    }
    let ready = has(&status.ready);
    let failed = status.failed.iter().find(|it| it.version == version);
    let failed = failed.map(|it| it.reason.clone());
    let preparing = status.preparing.as_ref();
    let why = preparing.and_then(|it| it.why.clone());
    let stuck = preparing.is_none_or(|it| it.state == Preparing::FAILED);
    let Some(press) = &target.press else {
        return if ready || has(&status.running) {
            (Step::Done, Computer::READY, None)
        } else if failed.is_some() {
            // Only somebody who wants it has it tried again.
            (Step::Done, Computer::CANT, failed)
        } else if stuck {
            let state = if why.is_some() {
                Computer::CANT
            } else {
                Computer::PREPARING
            };
            (Step::Prepare, state, why)
        } else {
            (Step::Wait, Computer::PREPARING, why)
        };
    };
    let told = status.presses.contains(press);
    let wants = has(&status.wanted);
    if told && !wants {
        return match failed {
            Some(reason) => (Step::Done, Computer::WENT_BACK, Some(reason)),
            // Somebody there chose otherwise.
            None if ready => (Step::Done, Computer::READY, None),
            None => (Step::Done, Computer::PREPARING, why),
        };
    }
    // It may want a later one, which it was asked for elsewhere.
    let step = if wants && (told || status.wanted.as_deref() != Some(version)) {
        Step::Wait
    } else {
        Step::Go
    };
    if ready || has(&status.running) {
        (step, Computer::UPDATING, None)
    } else {
        // It goes on once it is ready, which may take until its disk has room.
        (step, Computer::PREPARING, why)
    }
}

/// The version of a linked computer that this one goes on to without being
/// told: a later one that has proven itself there and hasn't failed here.
pub fn follows(running: &str, state: &State, there: &Status) -> Option<String> {
    let version = there.running.as_deref()?;
    let proven = there.serving && there.selected.as_deref() == Some(version);
    let refused =
        state.failed.iter().any(|it| {
            it.version == version && it.retry.is_none_or(|retry| now().as_secs() < retry)
        }) || state.withdrawn.iter().any(|it| it.version == version)
            || there.withdrawn.iter().any(|it| it == version);
    let wanted = state.wanted.as_ref();
    let wanted = wanted.is_some_and(|wanted| reaches(&wanted.version, version));
    (proven && !refused && !wanted && is_release(version) && later(version, running))
        .then(|| version.to_owned())
}

/// What a service has to do for the version somebody wants here.
#[derive(Clone, Debug)]
pub enum Own {
    Nothing,
    /// Get that version ready.
    Prepare(String),
    /// Go on as this one, which may be later than the one that is wanted.
    Update(Box<Tree>),
}

/// What the service `running` has to do now. This is also how a computer that
/// was off catches up.
pub fn own(install: &Install, running: &Tree) -> Result<Own> {
    let Some(wanted) = install.state().wanted else {
        return Ok(Own::Nothing);
    };
    // In its first minute it may still have to go back.
    if reaches(running.version(), &wanted.version) || install.current()?.name() != running.name() {
        return Ok(Own::Nothing);
    }
    let next = install.next()?;
    let next = next
        .filter(|next| next.name() != running.name() && reaches(next.version(), &wanted.version));
    Ok(next.map_or(Own::Prepare(wanted.version), |next| {
        Own::Update(Box::new(next))
    }))
}

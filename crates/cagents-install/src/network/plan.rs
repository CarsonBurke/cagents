//! The side that asks: what a press on this computer means for the others, and
//! when this computer goes on by itself.

use super::{Preparing, Status, is_release, later, reaches};
use crate::{Install, Lock, Result, State, Target, Tree, Wanted};
use std::time::Duration;

/// How far a linked computer is, in the words that windows are given.
pub mod computer {
    /// It wasn't asked yet, or there was nothing to ask.
    pub const UNKNOWN: &str = "unknown";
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
        return (step, computer::UPDATED, None);
    }
    if let Some(cant) = &status.cant {
        return (Step::Done, computer::CANT, Some(cant.clone()));
    }
    if status.withdrawn.iter().any(|it| it == version) {
        let says = format!("{version} was taken back");
        return (Step::Done, computer::CANT, Some(says));
    }
    let ready = has(&status.ready);
    let failed = status.failed.iter().find(|it| it.version == version);
    let failed = failed.map(|it| it.reason.clone());
    let preparing = status.preparing.as_ref();
    let offline = preparing.is_some_and(|it| it.state == Preparing::OFFLINE);
    let why = preparing
        .and_then(|it| it.why.clone())
        .or_else(|| offline.then(|| "It can't reach the release server".to_owned()));
    let stuck = preparing.is_none_or(|it| it.state == Preparing::FAILED);
    let Some(press) = &target.press else {
        return if ready || has(&status.running) {
            (Step::Done, computer::READY, None)
        } else if failed.is_some() {
            // Only somebody who wants it has it tried again.
            (Step::Done, computer::CANT, failed)
        } else if stuck {
            let state = if why.is_some() {
                computer::CANT
            } else {
                computer::PREPARING
            };
            (Step::Prepare, state, why)
        } else {
            (Step::Wait, computer::PREPARING, why)
        };
    };
    let told = status.presses.contains(press);
    let wants = has(&status.wanted);
    if told && !wants {
        return match failed {
            Some(reason) => (Step::Done, computer::WENT_BACK, Some(reason)),
            // Somebody there chose otherwise.
            None if ready => (Step::Done, computer::READY, None),
            None => (Step::Done, computer::PREPARING, why),
        };
    }
    // It may want a later one, which it was asked for elsewhere.
    let step = if wants && (told || status.wanted.as_deref() != Some(version)) {
        Step::Wait
    } else {
        Step::Go
    };
    if ready || has(&status.running) {
        (step, computer::UPDATING, None)
    } else {
        // It goes on once it is ready, which may take until its disk has room.
        (step, computer::PREPARING, why)
    }
}

/// What the linked computers are to do, the first first: what somebody pressed
/// for, and then to have the version `coming` here ready as well. `proven`
/// says that everything works in the version `running` here.
pub fn aims(state: &State, running: &str, proven: bool, coming: Option<&str>) -> Vec<Target> {
    let pressed = state
        .target
        .as_ref()
        .filter(|it| !is_ahead(state, &it.version) && !is_stale(it, state, running));
    let pressed = pressed.map(|target| Target {
        // One that doesn't work here must never reach the others.
        press: (proven && reaches(running, &target.version))
            .then(|| target.press.clone())
            .flatten(),
        ..target.clone()
    });
    let newest = pressed.as_ref().map_or(running, |it| it.version.as_str());
    let coming = coming.filter(|it| {
        is_release(it) && !is_ahead(state, it) && later(it, newest) && later(it, running)
    });
    let coming = coming.map(|version| Target {
        version: version.to_owned(),
        press: None,
        agent: false,
    });
    pressed.into_iter().chain(coming).collect()
}

/// Whether `version` is later than what everybody is offered. Whoever named it
/// or takes versions early wants it on that computer alone, and one that was
/// taken back must not get around.
fn is_ahead(state: &State, version: &str) -> bool {
    let offered = state.checked.as_ref();
    let offered = offered.and_then(|it| it.version.as_deref());
    offered.is_some_and(|offered| later(version, offered))
}

/// Whether nothing comes of `target` for the linked computers any more: it did
/// not work here, somebody went back, or it is not offered to them. It is best
/// forgotten, so that a later version doesn't bring it back.
pub fn is_stale(target: &Target, state: &State, running: &str) -> bool {
    if reaches(running, &target.version) {
        return is_ahead(state, &target.version);
    }
    let wanted = state.wanted.as_ref();
    !wanted.is_some_and(|it| reaches(&it.version, &target.version))
}

/// Forgets a press for the linked computers, unless there was another since.
pub fn forget(install: &Install, lock: &Lock, target: &Target) -> Result<State> {
    install.update_state(lock, |state| {
        state.target.take_if(|it| it == target);
    })
}

/// Somebody pressed the button here: this computer is to go on to `version`,
/// and the linked ones after it. `press` is a name nobody gave another one.
pub fn press(
    install: &Install,
    lock: &Lock,
    running: &Tree,
    version: &str,
    press: &str,
    agent: bool,
) -> Result<State> {
    install.update_state(lock, |state| {
        if !reaches(running.version(), version) {
            state.want(Wanted {
                version: version.to_owned(),
                by: None,
                press: Some(press.to_owned()),
            });
        }
        // What a person wants for every computer, an agent can't narrow.
        let person = state.target.as_ref().is_some_and(|it| {
            !it.agent && reaches(&it.version, version) && !is_stale(it, state, running.version())
        });
        if !(agent && person) {
            state.target = Some(Target {
                version: version.to_owned(),
                press: Some(press.to_owned()),
                agent,
            });
        }
    })
}

/// Whether this computer goes on to `next`, which is ready here, without being
/// told: that very version has proven itself on a linked one that says `there`.
/// One that isn't offered to everybody stays with those who asked for it.
pub fn follows(state: &State, next: &str, there: &Status) -> bool {
    let offered = state.checked.as_ref();
    let offered = offered.is_some_and(|it| it.version.as_deref() == Some(next));
    let runs = |it: &Option<String>| it.as_deref() == Some(next);
    let proven = there.serving && runs(&there.running) && runs(&there.selected);
    let refused = state.failed.iter().any(|it| it.version == next)
        || state.withdrawn.iter().any(|it| it.version == next)
        || there.withdrawn.iter().any(|it| it == next);
    offered && proven && !refused && is_release(next)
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

/// How long to leave a computer alone that didn't answer or had to be asked
/// again, after `times` times in a row.
pub fn pause(times: usize) -> Duration {
    const MINUTES: [u64; 4] = [1, 2, 5, 15];
    Duration::from_secs(60 * MINUTES.get(times.saturating_sub(1)).unwrap_or(&60))
}

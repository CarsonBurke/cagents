//! The side that asks: what a press on this computer means for the others, and
//! when this computer goes on by itself.

use super::{Preparing, Status, is_release, later, reaches};
use crate::{Install, Lock, Result, State, Target, Tree, Wanted, state::now};
use std::time::Duration;

/// How far a linked computer is, in the words that windows are given.
pub mod computer {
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
    let why = preparing.and_then(|it| it.why.clone());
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
        .filter(|it| !is_stale(it, state, running));
    let pressed = pressed.map(|target| Target {
        // One that doesn't work here must never reach the others.
        press: (proven && reaches(running, &target.version))
            .then(|| target.press.clone())
            .flatten(),
        ..target.clone()
    });
    let newest = pressed.as_ref().map_or(running, |it| it.version.as_str());
    let coming = coming.filter(|it| is_release(it) && later(it, newest) && later(it, running));
    let coming = coming.map(|version| Target {
        version: version.to_owned(),
        press: None,
        agent: false,
    });
    pressed.into_iter().chain(coming).collect()
}

/// Whether nothing comes of `target` any more: it did not work here, or
/// somebody went back.
fn is_stale(target: &Target, state: &State, running: &str) -> bool {
    let wanted = state.wanted.as_ref();
    let wanted = wanted.is_some_and(|it| reaches(&it.version, &target.version));
    !wanted && !reaches(running, &target.version)
}

/// Forgets a press for the linked computers that did not work out here, so
/// that a later version doesn't bring it back.
pub fn forget_stale(install: &Install, lock: &Lock, running: &Tree) -> Result<State> {
    install.update_state(lock, |state| {
        let stale = |it: &Target| is_stale(it, state, running.version());
        if state.target.as_ref().is_some_and(stale) {
            state.target = None;
        }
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

/// How long to leave a computer alone that didn't answer or had to be asked
/// again, after `times` times in a row.
pub fn pause(times: usize) -> Duration {
    const MINUTES: [u64; 4] = [1, 2, 5, 15];
    Duration::from_secs(60 * MINUTES.get(times.saturating_sub(1)).unwrap_or(&60))
}

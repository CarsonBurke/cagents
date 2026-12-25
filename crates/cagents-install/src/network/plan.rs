//! The side that asks: what a press on this computer means for the others, and
//! when this computer goes on by itself.

use super::{Preparing, Status, is_release, later, reaches};
use crate::{Install, Lock, Result, State, Target, Tree, Wanted, state::now};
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
    /// It can't for now, and only somebody there changes that.
    Later,
    /// There is nothing more to ask of it for this target.
    Done,
}

/// Where a computer that says `status` stands, and what it has to be told so
/// that it reaches `target`.
pub fn stands(status: &Status, target: &Target) -> (Step, &'static str, Option<String>) {
    let version = target.version.as_str();
    let has = |it: &Option<String>| it.as_deref().is_some_and(|it| reaches(it, version));
    let press = target.press.as_ref();
    let told = press.is_none_or(|press| status.presses.contains(press));
    let selected = has(&status.selected);
    // One without a service is what it starts next.
    let runs = match &status.running {
        Some(_) => has(&status.running) && status.serving,
        None => selected,
    };
    if runs {
        let step = if !selected {
            // In its first minute it may still go back.
            Step::Wait
        } else if told || status.cant.is_some() {
            Step::Done
        } else {
            // Or the press would bring it back once somebody there goes back
            // from that version.
            Step::Go
        };
        return (step, computer::UPDATED, None);
    }
    if let Some(cant) = &status.cant {
        return (Step::Later, computer::CANT, Some(cant.clone()));
    }
    if status.withdrawn.iter().any(|it| it == version) {
        let says = format!("cagents {version} was taken back");
        return (Step::Later, computer::CANT, Some(says));
    }
    let ready = has(&status.ready);
    // It may have gone on to a later one than it was told to.
    let failed = |later: bool| {
        let failed = status
            .failed
            .iter()
            .find(|it| it.version == version || later && reaches(&it.version, version));
        failed.map(|it| isnt_used(&it.version, &it.reason))
    };
    let off = || {
        let says = "cagents isn't running there. It updates once it is";
        (Step::Later, computer::ASLEEP, Some(says.to_owned()))
    };
    let is_off = status.running.is_none();
    let preparing = status.preparing.as_ref();
    let offline = preparing.is_some_and(|it| it.state == Preparing::OFFLINE);
    let why = preparing
        .and_then(|it| it.why.clone())
        .or_else(|| offline.then(|| "It can't reach the release server".to_owned()));
    let stuck = preparing.is_none_or(|it| it.state == Preparing::FAILED);
    if press.is_none() {
        return if ready || has(&status.running) {
            (Step::Done, computer::READY, None)
        } else if let Some(failed) = failed(false) {
            // Only somebody who wants it has it tried again.
            (Step::Done, computer::CANT, Some(failed))
        } else if is_off {
            off()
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
    }
    let wants = has(&status.wanted);
    if told && !wants {
        return if let Some(failed) = failed(true) {
            (Step::Done, computer::WENT_BACK, Some(failed))
        } else if ready {
            // Somebody there chose otherwise.
            (Step::Done, computer::READY, None)
        } else {
            let says = format!("It doesn't go on to cagents {version} any more");
            (Step::Done, computer::CANT, Some(says))
        };
    }
    // It may want a later one, which it was asked for elsewhere.
    let step = if wants && (told || status.wanted.as_deref() != Some(version)) {
        Step::Wait
    } else {
        Step::Go
    };
    if is_off && step == Step::Wait {
        off()
    } else if let Some(trouble) = status.trouble.as_ref().filter(|_| wants) {
        (step, computer::CANT, Some(trouble.clone()))
    } else if ready || has(&status.running) {
        (step, computer::UPDATING, None)
    } else {
        // It goes on once it is ready, which may take until its disk has room.
        (step, computer::PREPARING, why)
    }
}

/// Why a computer runs another version than `version`: that one didn't work
/// there, or somebody went back from it.
pub(super) fn isnt_used(version: &str, reason: &str) -> String {
    let says = format!("cagents {version} isn't used there. {reason}");
    says.trim_end().to_owned()
}

/// What the linked computers are to do, the first first: what somebody pressed
/// for, and then to have the version `coming` here ready as well. `proven`
/// says that everything works in the version `running` here.
pub fn aims(state: &State, running: &str, proven: bool, coming: Option<&str>) -> Vec<Target> {
    let pressed = state
        .targets
        .iter()
        .filter(|it| is_offered(state, &it.version) && !is_stale(it, state, running));
    let mut aims: Vec<_> = pressed
        .map(|target| Target {
            // One that doesn't work here must never reach the others.
            press: (proven && reaches(running, &target.version))
                .then(|| target.press.clone())
                .flatten(),
            ..target.clone()
        })
        .collect();
    let newest = aims.last().map_or(running, |it| it.version.as_str());
    let coming = coming.filter(|it| {
        is_release(it) && is_offered(state, it) && later(it, newest) && later(it, running)
    });
    let coming = coming.map(|version| Target {
        version: version.to_owned(),
        ..Target::default()
    });
    aims.extend(coming);
    aims
}

/// What is left of `aims` for one computer. What an agent pressed for only gets
/// ready where agents aren't `allowed`, and nobody updates twice in a row.
pub fn aims_for(allowed: bool, aims: &[Target]) -> Vec<Target> {
    let mut aims = aims.to_vec();
    for aim in aims.iter_mut().filter(|aim| aim.agent && !allowed) {
        aim.press = None;
    }
    let pressed = aims.iter().rposition(|aim| aim.press.is_some());
    aims.split_off(pressed.unwrap_or(0))
}

/// Whether `target` is among what is asked of the others with its press. If it
/// isn't, they haven't been told of it, however little is left to say.
pub fn is_told(target: &Target, aims: &[Target]) -> bool {
    target.press.is_some() && aims.contains(target)
}

/// The newest version that everybody is offered, as far as is known.
fn newest(state: &State) -> Option<&str> {
    state.checked.as_ref()?.version.as_deref()
}

/// Whether `version` may be told to others. A later one than everybody is
/// offered may not: whoever named it or takes versions early wants it on that
/// computer alone. And one that was taken back must not get around.
fn is_offered(state: &State, version: &str) -> bool {
    newest(state).is_some_and(|newest| !later(version, newest)) && !is_withdrawn(state, version)
}

fn is_withdrawn(state: &State, version: &str) -> bool {
    state.withdrawn.iter().any(|it| it.version == version)
}

/// Whether nothing comes of `target` for the linked computers any more: it did
/// not work here, somebody went back, or it is not offered to them. It is best
/// forgotten, so that a later version doesn't bring it back.
pub fn is_stale(target: &Target, state: &State, running: &str) -> bool {
    if is_withdrawn(state, &target.version) {
        return true;
    }
    if reaches(running, &target.version) {
        return newest(state).is_some_and(|newest| later(&target.version, newest));
    }
    let wanted = state.wanted.as_ref();
    !wanted.is_some_and(|it| reaches(&it.version, &target.version))
}

/// Forgets a press for the linked computers, unless there was another since.
pub fn forget(install: &Install, lock: &Lock, target: &Target) -> Result<State> {
    install.update_state(lock, |state| state.targets.retain(|it| it != target))
}

/// Somebody pressed the button here: this computer is to go on to `version`,
/// unless it runs that already, and the linked ones after it. `press` is a name
/// nobody gave another one, and `named` says that they asked for this very
/// version, which is remembered only if it isn't offered anyway: one that is
/// must not come once it no longer is. An agent can add to what a person or
/// somebody else wants, but takes nothing back.
pub fn press(
    install: &Install,
    lock: &Lock,
    running: &Tree,
    version: &str,
    press: &str,
    named: bool,
    agent: bool,
) -> Result<State> {
    install.update_state(lock, |state| {
        let before = state.wanted.as_ref();
        let stays = agent && before.is_some_and(|it| !later(version, &it.version));
        if !reaches(running.version(), version) && !stays {
            let named = named && !is_offered(state, version)
                || before.is_some_and(|it| it.named && it.version == version);
            state.want(Wanted {
                version: version.to_owned(),
                by: None,
                press: Some(press.to_owned()),
                named,
                tries: 0,
            });
        }
        // Only this computer has one that was built here.
        if !is_release(version) {
            return;
        }
        let mut targets = std::mem::take(&mut state.targets);
        targets.retain(|it| agent && !is_stale(it, state, running.version()));
        let covers = |it: &Target| {
            reaches(&it.version, version) && (!it.agent || later(&it.version, version))
        };
        if !targets.iter().any(covers) {
            targets.retain(|it| !it.agent);
            targets.push(Target {
                version: version.to_owned(),
                press: Some(press.to_owned()),
                agent,
                at: now().as_secs(),
            });
        }
        state.targets = targets;
    })
}

/// Whether this computer goes on to `next`, which is ready here, without being
/// told: that very version has proven itself on a linked one that says `there`.
/// One that isn't offered to everybody stays with those who asked for it.
pub fn follows(state: &State, next: &str, there: &Status) -> bool {
    let offered = newest(state) == Some(next);
    let runs = |it: &Option<String>| it.as_deref() == Some(next);
    let proven = there.serving && runs(&there.running) && runs(&there.selected);
    let now = now().as_secs();
    let refused = state
        .failed
        .iter()
        .any(|it| it.version == next && it.is_active(now))
        || is_withdrawn(state, next)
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

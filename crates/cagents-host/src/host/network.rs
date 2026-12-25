//! Brings this computer to the version somebody wants here, and the linked
//! computers to the one somebody pressed for here.
//!
//! What is wanted is on disk, see [`crate::install::network`]: a press, another
//! computer and a restart in the middle all leave the same few words there, and
//! this looks again at whatever they are now. This computer goes first. Only
//! once everything goes on in the new version does it tell the others.

mod links;

use std::{
    io,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use self::links::{Dial, Line, Links};
use super::{
    client::any_version,
    next_version::Handle,
    service::{self, Next},
    state::SharedHost,
};
use crate::{
    device::{self, Call, Heard, Linked},
    install::{
        Install, State, Tree, Wanted,
        network::{self, Own, later},
    },
    process::clock::SleepWatch,
    supervisor::{self, Unfit},
    terminal_ipc::{StartupState, any_version::Preparing},
    update::{
        direct::Answer,
        face::{Offer, Status, WentBack},
    },
};

/// How often it looks although nothing said that anything changed.
const TICK: Duration = Duration::from_secs(30);
/// The same while one version takes over from another.
const SHORT_TICK: Duration = Duration::from_millis(250);
/// A nap shorter than this leaves connections as they were.
const NAP: Duration = Duration::from_secs(60);
/// How long the button waits for linked computers that still get ready.
const TOGETHER: Duration = Duration::from_secs(10 * 60);
/// How long somebody who presses waits to hear what the newest version is.
const LOOKING: Duration = Duration::from_secs(30);

const UNMANAGED: &str = "This cagents wasn't installed by its own installer, so it can't update \
                         itself";

/// Starts it, unless this build never updates itself.
pub(super) fn start(host: &SharedHost) -> io::Result<()> {
    let Some(handle) = host.services().next_version() else {
        return Ok(());
    };
    let (install, running) = Install::of_running().map_err(io::Error::other)?;
    let heard = Arc::<Mutex<Vec<(u64, Heard)>>>::default();
    let next_version = handle.clone();
    let dial = dial(Arc::clone(&heard), handle.clone());
    let by = crate::mobile::host_name().unwrap_or_else(|| "another computer".into());
    let network = Arc::new(Mutex::new(Network {
        install,
        running,
        handle,
        links: Links::new(by, dial),
        heard,
        linked: Vec::new(),
        sleeps: SleepWatch::new(NAP),
        network: cagents_stage::network(),
        arrived: false,
        unfit: None,
        asked: None,
        ready: None,
        trouble: None,
    }));
    // The thread alone keeps it, so that every conversation ends with it.
    host.services().set_network(Arc::downgrade(&network));
    let host = Arc::downgrade(host);
    service::spawn("cagents-network", TICK, move || {
        let Some(observed) = next_version.changed().generation() else {
            return Next::Stop;
        };
        let Some(host) = host.upgrade() else {
            return Next::Stop;
        };
        let again = lock(&network).step(&host, Instant::now()).again;
        drop(host);
        if next_version.changed().wait(observed, Some(again)) {
            Next::Continue
        } else {
            Next::Stop
        }
    })
    .map(drop)
}

fn dial(heard: Arc<Mutex<Vec<(u64, Heard)>>>, handle: Handle) -> Dial {
    Box::new(move |number, device| {
        let (heard, handle) = (Arc::clone(&heard), handle.clone());
        let call = Call::begin(device, move |said| {
            let mut heard = heard.lock().unwrap_or_else(PoisonError::into_inner);
            heard.push((number, said));
            drop(heard);
            handle.changed().notify();
        })?;
        Ok(Box::new(call) as Box<dyn Line>)
    })
}

fn lock(network: &Mutex<Network>) -> MutexGuard<'_, Network> {
    network.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(in crate::host) struct Network {
    install: Install,
    running: Tree,
    handle: Handle,
    links: Links,
    /// What was said in which conversation and is still to be taken in.
    heard: Arc<Mutex<Vec<(u64, Heard)>>>,
    /// The linked computers as last read.
    linked: Vec<Linked>,
    sleeps: SleepWatch,
    network: u64,
    /// It was told that this version has taken over from another one.
    arrived: bool,
    /// The last version that didn't take this one's place, once that is
    /// written down.
    unfit: Option<Unfit>,
    /// The wish for which a version was last asked for.
    asked: Option<Wanted>,
    /// The version that is ready here, since when, and whether it is offered.
    ready: Option<(String, Instant, bool)>,
    /// Why this version can't be replaced.
    trouble: Option<String>,
}

/// What a look at everything comes to.
struct Seeing {
    /// When to look again at the latest.
    again: Duration,
    /// Why nothing comes of what somebody wants here, for now.
    stuck: Option<String>,
}

impl Network {
    fn step(&mut self, host: &SharedHost, now: Instant) -> Seeing {
        if self.moved() {
            self.links.wake(now);
        }
        let heard = {
            let mut heard = self.heard.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *heard)
        };
        for (number, said) in heard {
            self.links.hear(number, said, now);
        }

        let line = host.services().supervisor();
        // Read before how the last one ended, which is only known once none is
        // on its way any more.
        let coming = line.wanted();
        let trial = line.trial();
        // One that is still restoring may yet turn out not to work.
        let ready = host.startup_state() == StartupState::Ready;
        let selected = self.is_selected();
        let healthy = trial.as_ref().is_some_and(|trial| trial.healthy);
        let proven = ready && (selected || healthy);
        let proving = trial.is_some() && !healthy;
        let before = trial
            .and_then(|trial| self.tree(&trial.before))
            .map(|before| before.version().to_owned());
        // One that somebody goes back to has proven itself before.
        let returned = before
            .as_deref()
            .is_some_and(|before| later(before, self.running.version()));
        let mut news = News::default();
        if (healthy || returned) && !std::mem::replace(&mut self.arrived, true) {
            news.updated = before.filter(|before| before != self.running.version());
        }
        let settled = match self.write_down_unfit(&line) {
            Ok(went_back) => {
                news.went_back = went_back;
                true
            }
            Err(error) => {
                tracing::warn!(%error, "can't write down that a version doesn't work here");
                false
            }
        };

        let next = self.handle.next().map(|next| next.version);
        if ready && selected && settled && coming.is_none() {
            self.follow(next.as_deref());
            self.go_on(host);
        }
        // It may have just begun.
        let coming = line.wanted();
        let again = if coming.is_some() || proving {
            SHORT_TICK
        } else {
            TICK
        };
        let state = self.install.state();
        let wants = state.wanted.is_some();
        self.tell_others(&state, proven, next.as_deref(), now);

        let seen = Seen {
            running: self.running.version().to_owned(),
            wanted: state.wanted.map(|wanted| wanted.version),
            coming: coming
                .and_then(|program| self.tree(&program))
                .map(|tree| tree.version().to_owned()),
            on_trial: proving && !returned,
            offer: self.offer(next.filter(|_| selected), now),
            preparing: self.handle.preparing(),
            back: self
                .install
                .before(&self.running)
                .ok()
                .flatten()
                .map(|before| before.version().to_owned()),
            trouble: self.trouble.clone(),
        };
        let computers = self.links.computers();
        let mut stuck = None;
        host.services().update_board().change(|status| {
            seen.show(news, status);
            status.computers = computers;
            let here = &status.here;
            stuck = here
                .trouble
                .clone()
                .filter(|_| wants && here.updating.is_none());
        });
        Seeing { again, stuck }
    }

    /// Writes down that somebody wants `version` here and on the linked
    /// computers.
    fn press(&mut self, version: &str, agent: bool) -> Result<(), String> {
        let state = self.install.state();
        if state.withdrawn.iter().any(|it| it.version == version) {
            return Err(format!("cagents {version} was taken back"));
        }
        let press = uuid::Uuid::new_v4().to_string();
        let state = self
            .install
            .lock()
            .and_then(|lock| {
                network::press(&self.install, &lock, &self.running, version, &press, agent)
            })
            .map_err(|error| error.to_string())?;
        let is_ready = self
            .handle
            .next()
            .is_some_and(|next| next.version == version);
        let offered = state.checked.and_then(|checked| checked.version);
        if !is_ready && offered.as_deref() != Some(version) {
            // Somebody named it, so it needn't be offered to everybody.
            self.handle.ask(Some(version))?;
            self.asked = state.wanted;
        }
        Ok(())
    }

    /// Has the version from before take over again. Returns which one that is.
    fn go_back(&mut self, host: &SharedHost) -> Result<String, String> {
        let before = self
            .install
            .before(&self.running)
            .map_err(|error| error.to_string())?
            .ok_or("There is no earlier version on this computer to go back to")?;
        any_version::update(host, Some(before.root())).map_err(|refused| refused.why)?;
        let version = before.version().to_owned();
        // This one serves until that one is ready, so there is time to say
        // that it isn't to be offered again, here or on the linked computers.
        let refused = self.install.lock().and_then(|lock| {
            let why = format!("Somebody went back to {version}");
            self.install.refuse(&lock, &self.running, &why, None)?;
            if let Some(target) = self.install.state().target {
                network::forget(&self.install, &lock, &target)?;
            }
            Ok(())
        });
        if let Err(error) = refused {
            tracing::warn!(%error, "the version that somebody goes back from will be offered again");
        }
        Ok(version)
    }

    /// Whether this computer slept or joined another network since the last
    /// step.
    fn moved(&mut self) -> bool {
        let before = std::mem::replace(&mut self.network, cagents_stage::network());
        let joined = self.network != before && self.network != 0;
        self.sleeps.slept().is_some() || joined
    }

    /// Whether this version is the one that everything starts.
    fn is_selected(&self) -> bool {
        self.install
            .current()
            .is_ok_and(|current| current.name() == self.running.name())
    }

    /// The version here that `program` belongs to.
    fn tree(&self, program: &Path) -> Option<Tree> {
        let root = any_version::tree_of(program.to_owned())?;
        let tree = self.install.tree(root.file_name()?.to_str()?).ok()?;
        (tree.root() == root).then_some(tree)
    }

    /// Remembers that a version didn't work in this one's place, so that it
    /// isn't tried again before somebody asks for it. Returns it the first
    /// time.
    fn write_down_unfit(
        &mut self,
        line: &supervisor::Line,
    ) -> crate::install::Result<Option<WentBack>> {
        let unfit = line.unfit();
        if unfit == self.unfit {
            return Ok(None);
        }
        let mut went_back = None;
        if let Some(unfit) = &unfit
            && let Some(tree) = self.tree(&unfit.program)
        {
            let reason = sentence(&unfit.reason);
            let lock = self.install.lock()?;
            self.install.refuse(&lock, &tree, &reason, None)?;
            // Somebody may have been on the way back from this one, which is
            // what works now.
            let running = self.running.name();
            self.install.update_state(&lock, |state| {
                state.failed.retain(|failed| failed.tree != running);
            })?;
            went_back = Some(WentBack {
                version: tree.version().to_owned(),
                reason,
            });
        }
        self.unfit = unfit;
        Ok(went_back)
    }

    /// Goes on to `next` if a linked computer runs it well.
    fn follow(&self, next: Option<&str>) {
        let state = self.install.state();
        let (Some(next), None) = (next, &state.wanted) else {
            return;
        };
        let proven = |(_, there): &(&str, &network::Status)| network::follows(&state, next, there);
        let Some((name, _)) = self.links.theirs().find(proven) else {
            return;
        };
        let wanted = self.install.lock().and_then(|lock| {
            self.install.update_state(&lock, |state| {
                state.want(Wanted {
                    version: next.to_owned(),
                    by: Some(name.to_owned()),
                    press: None,
                });
            })
        });
        match wanted {
            Ok(_) => tracing::info!(
                version = next,
                "a linked computer runs it, so this one will"
            ),
            Err(error) => tracing::warn!(%error, "can't follow a linked computer yet"),
        }
    }

    /// Goes on to the version that somebody wants here, or gets it ready.
    fn go_on(&mut self, host: &SharedHost) {
        let trouble = match network::own(&self.install, &self.running) {
            Ok(Own::Nothing) => None,
            Ok(Own::Prepare(_)) => {
                let wanted = self.install.state().wanted;
                if self.asked != wanted {
                    self.asked = wanted;
                    // It reads by itself which one, and whether that is still
                    // offered.
                    if let Err(error) = self.handle.ask(None) {
                        tracing::warn!(%error, "can't look for the version that is wanted here");
                    }
                }
                None
            }
            Ok(Own::Update(tree)) => match any_version::update(host, Some(tree.root())) {
                Ok(()) => {
                    tracing::info!(version = tree.version(), "another version takes over");
                    None
                }
                Err(refused) => {
                    tracing::info!(why = refused.why, "another version can't take over yet");
                    (!refused.retry).then_some(refused.why)
                }
            },
            Err(error) => {
                tracing::warn!(%error, "can't tell what is wanted here");
                None
            }
        };
        self.trouble = trouble;
    }

    /// Has the linked computers get ready, and go on once this version has
    /// proven itself here.
    fn tell_others(&mut self, state: &State, proven: bool, next: Option<&str>, now: Instant) {
        match device::linked() {
            Ok(linked) => self.linked = linked,
            Err(error) => tracing::warn!(%error, "the linked computers can't be read"),
        }
        let running = self.running.version();
        let aims = network::aims(state, running, proven, next);
        // An agent may use only those computers a person allowed it.
        let allowed = if aims.iter().any(|aim| aim.agent && aim.press.is_some()) {
            super::device_trust::allowed_links().unwrap_or_else(|error| {
                tracing::warn!(%error, "can't tell which computers agents may use");
                Default::default()
            })
        } else {
            Default::default()
        };
        let asked = self.linked.iter().map(|linked| {
            let mut aims = aims.clone();
            for aim in &mut aims {
                if aim.agent && !allowed.contains_key(&linked.device.name) {
                    aim.press = None;
                }
            }
            (linked.clone(), aims)
        });
        self.links.aim(asked.collect(), now);
        self.links.tick(now, device::last_reached);

        let Some(target) = &state.target else {
            return;
        };
        let told = proven && !later(&target.version, running) && self.links.finished();
        if told || network::is_stale(target, state, running) {
            let forgotten = self
                .install
                .lock()
                .and_then(|lock| network::forget(&self.install, &lock, target));
            if let Err(error) = forgotten {
                tracing::info!(%error, "a press for the linked computers is forgotten later");
            }
        }
    }

    /// The version to offer: `next`, once those linked computers are ready
    /// that can be soon. From then on it stays.
    fn offer(&mut self, next: Option<String>, now: Instant) -> Option<String> {
        let version = next?;
        let (since, offered) = match &self.ready {
            Some((known, since, offered)) if *known == version => (*since, *offered),
            _ => (now, false),
        };
        let offered = offered || !self.links.waits() || now.duration_since(since) >= TOGETHER;
        self.ready = Some((version.clone(), since, offered));
        offered.then_some(version)
    }
}

/// What is said once.
#[derive(Default)]
struct News {
    /// The version this one took over from.
    updated: Option<String>,
    went_back: Option<WentBack>,
}

/// How it is with this computer.
struct Seen {
    running: String,
    /// The version somebody wants here.
    wanted: Option<String>,
    /// The version that is taking over.
    coming: Option<String>,
    /// This one has taken over, and not everything goes on yet.
    on_trial: bool,
    offer: Option<String>,
    preparing: Option<Preparing>,
    back: Option<String>,
    trouble: Option<String>,
}

impl Seen {
    fn show(self, news: News, status: &mut Status) {
        let here = &mut status.here;
        let wanted = self.wanted.filter(|wanted| later(wanted, &self.running));
        let offline = self.preparing.as_ref().and_then(why_offline);
        let why = self.preparing.as_ref().and_then(|it| it.why.clone());
        let goes_on = why.is_none() && offline.is_none();
        // Without a network it goes on by itself, which only somebody who
        // waits for it needs to know.
        let trouble = why.or(offline.filter(|_| wanted.is_some()));
        here.trouble = self.trouble.or(trouble);
        here.updating = self
            .coming
            .or_else(|| wanted.filter(|_| here.trouble.is_none()))
            .or_else(|| self.on_trial.then(|| self.running.clone()));
        here.preparing = self.preparing.and_then(|it| it.version).filter(|_| goes_on);
        here.back = self.back;
        status.offer = self
            .offer
            .filter(|_| here.updating.is_none())
            .map(|version| Offer {
                notes: Some(crate::update::release_notes(&version)),
                version,
            });
        if news.updated.is_some() {
            here.updated = news.updated;
        }
        // It is of no interest any more once there is another one, or somebody
        // tries the same one again.
        let (updating, offer) = (&here.updating, &status.offer);
        here.went_back.take_if(|it| {
            updating.is_some()
                || offer
                    .as_ref()
                    .is_some_and(|other| other.version != it.version)
        });
        if news.went_back.is_some() {
            here.went_back = news.went_back;
        }
        here.running = self.running;
    }
}

/// Why nothing can be got ready just now, though it goes on by itself.
fn why_offline(preparing: &Preparing) -> Option<String> {
    (preparing.state == Preparing::OFFLINE).then(|| "The release server can't be reached".into())
}

/// `clause` as a sentence of its own.
fn sentence(clause: &str) -> String {
    let mut rest = clause.chars();
    rest.next()
        .map(|first| first.to_uppercase().chain(rest).collect())
        .unwrap_or_default()
}

/// Somebody presses the button on this computer, for `version` or the newest
/// one: this computer goes on to it, and then the linked ones. `agent` says
/// that it wasn't a person. None if this service can't be replaced while it
/// runs, so that somebody else has to do it.
pub(in crate::host) fn press(
    host: &SharedHost,
    version: Option<&str>,
    agent: bool,
) -> Option<Answer> {
    let network = host.services().network()?;
    if !host.services().supervisor().is_kept() {
        return None;
    }
    Some(match go_to(host, &network, version, agent) {
        Ok(Some(version)) => Answer::Switching(version),
        Ok(None) => Answer::Newest,
        Err(why) => Answer::Failed(why),
    })
}

fn go_to(
    host: &SharedHost,
    network: &Mutex<Network>,
    version: Option<&str>,
    agent: bool,
) -> Result<Option<String>, String> {
    let (handle, running) = {
        let network = lock(network);
        (network.handle.clone(), network.running.version().to_owned())
    };
    let version = match version {
        Some(version) => version.to_owned(),
        // It may have to look first, for which nobody else waits.
        None => match newest(&handle)? {
            Some(version) => version,
            None => return Ok(None),
        },
    };
    if later(&running, &version) {
        return Err(format!(
            "cagents {version} is older than {running}, which runs here"
        ));
    }
    if !later(&version, &running) {
        return if cagents_stage::is_version(&version) {
            Ok(None)
        } else {
            Err(format!("{version:?} is not a version of cagents"))
        };
    }
    let mut network = lock(network);
    network.press(&version, agent)?;
    let stuck = network.step(host, Instant::now()).stuck;
    drop(network);
    // It has to look more often from now on.
    handle.changed().notify();
    stuck.map_or(Ok(Some(version)), Err)
}

/// The newest version there is, unless it runs already.
fn newest(handle: &Handle) -> Result<Option<String>, String> {
    if let Some(next) = handle.next() {
        return Ok(Some(next.version));
    }
    handle.ask(None)?;
    let until = Instant::now() + LOOKING;
    loop {
        let observed = handle
            .changed()
            .generation()
            .ok_or("The background service is stopping")?;
        let Some(preparing) = handle.preparing() else {
            return Ok(handle.next().map(|next| next.version));
        };
        if let Some(why) = why_offline(&preparing).or(preparing.why) {
            return Err(why);
        }
        if preparing.version.is_some() {
            return Ok(preparing.version);
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("Looking for a newer version takes long. Try again in a minute".into());
        }
        handle.changed().wait(observed, Some(left));
    }
}

/// Somebody wants the version from before back on this computer.
pub(in crate::host) fn back(host: &SharedHost) -> Answer {
    let Some(network) = host.services().network() else {
        return Answer::Failed(UNMANAGED.into());
    };
    let mut network = lock(&network);
    match network.go_back(host) {
        Ok(version) => {
            network.step(host, Instant::now());
            network.handle.changed().notify();
            Answer::Switching(version)
        }
        Err(why) => Answer::Failed(why),
    }
}

#[cfg(test)]
mod tests;

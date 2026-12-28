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
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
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
        Install, State, Target, Tree, Wanted,
        network::{self, Own, later},
    },
    process::clock::SleepWatch,
    supervisor::{self, Unfit},
    terminal_ipc::{
        StartupState,
        any_version::{Preparing, Refused},
    },
    update::{
        direct::Answer,
        face::{Offer, Status, WentBack},
    },
};

/// How often it looks although nothing said that anything changed.
const TICK: Duration = Duration::from_secs(30);
/// The same while it is about to be done with starting, which nobody says.
const SHORT_TICK: Duration = Duration::from_millis(250);
/// The same while another version can't take over for a moment, as while a
/// window opens or an installer is at work. Nobody says when that is over.
const HELD_UP_TICK: Duration = Duration::from_secs(1);
/// A nap shorter than this leaves connections as they were.
const NAP: Duration = Duration::from_secs(60);
/// A connection that comes and goes has nobody called more often than this.
const JOINS: Duration = Duration::from_secs(10 * 60);
/// How long the button waits for linked computers that still get ready.
const TOGETHER: Duration = Duration::from_secs(10 * 60);
/// How long somebody who presses waits to hear what the newest version is.
const LOOKING: Duration = Duration::from_secs(30);
/// How many times a computer tries to switch to a version for one press
/// (initial press plus up to two automatic retries) before stopping until a
/// person presses again.
pub(super) const MAX_SWITCH_TRIES: u32 = 3;

pub(super) fn too_many_tries(version: &str) -> String {
    format!(
        "It couldn't finish switching. Run `cagents update {version}` to try again, or wait for a newer version."
    )
}

const ISNT_STARTED: &str = "This version isn't the one that starts on this computer, so no other \
                            can follow it";
const UNMANAGED: &str = "This cagents wasn't installed by its own installer, so it can't update \
                         itself";

/// Network service prepared before clients are admitted, ready to spawn its
/// background loop once startup opens.
pub(super) struct Ready {
    network: Arc<Mutex<Network>>,
    next_version: Handle,
}

impl Ready {
    /// Spawns the background `cagents-network` loop.
    pub(super) fn start(self, host: &SharedHost) -> io::Result<()> {
        let Self {
            network,
            next_version,
        } = self;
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
}

/// Prepares the network service and seeds the update board read-only, unless
/// this build never updates itself. Call [`Ready::start`] once startup opens.
pub(super) fn prepare(host: &SharedHost) -> io::Result<Option<Ready>> {
    let Some(handle) = host.services().next_version() else {
        return Ok(None);
    };
    let (install, running) = Install::of_running().map_err(io::Error::other)?;
    let heard = Arc::<Mutex<Vec<(u64, Heard)>>>::default();
    let next_version = handle.clone();
    let dial = dial(Arc::clone(&heard), handle.clone());
    let by = crate::mobile::host_name().unwrap_or_else(|| "another computer".into());
    let links = Links::new(by, dial);
    let mut network = Network::new(install, running, handle, links, heard, asked_of_each);
    network.seed_board(host);
    let network = Arc::new(Mutex::new(network));
    let changed = next_version.clone();
    let line = host.services().supervisor();
    line.tell(move || changed.changed().notify());
    // The thread alone keeps it, so that every conversation ends with it.
    host.services().set_network(Access {
        trouble: Arc::clone(&lock(&network).trouble),
        network: Arc::downgrade(&network),
    });
    Ok(Some(Ready {
        network,
        next_version,
    }))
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

/// The service's own way to all this.
#[derive(Clone, Default)]
pub(in crate::host) struct Access {
    network: Weak<Mutex<Network>>,
    /// Why this service doesn't go on to the version that is wanted. It is
    /// read without waiting for a look that is going on.
    trouble: Arc<Mutex<Option<String>>>,
}

struct Network {
    install: Install,
    running: Tree,
    handle: Handle,
    links: Links,
    /// What was said in which conversation and is still to be taken in.
    heard: Arc<Mutex<Vec<(u64, Heard)>>>,
    sleeps: SleepWatch,
    network: u64,
    /// When joining another network last had everybody called.
    joined: Option<Instant>,
    /// It was told that this version has taken over from another one.
    arrived: bool,
    /// Everything works in this version.
    proven: bool,
    /// The last version that didn't take this one's place, once that is
    /// written down.
    unfit: Option<Unfit>,
    /// Unfit entry already published to the board by [`Self::seed_board`], so
    /// the first [`Self::step`] persists it without re-emitting a duplicate
    /// notice.
    seeded_unfit: Option<Unfit>,
    /// Whether [`Self::seed_board`] already published `updated` after a return,
    /// so the first [`Self::step`] persists it without re-emitting it.
    seeded_returned: bool,
    /// The wish for which a version was last asked for.
    asked: Option<Wanted>,
    /// The tree for which this daemon already recorded an automatic switch try.
    /// Put-offs undo the persisted increment so a blocked update never exhausts
    /// the cap, retrying the uncount if the install lock is momentarily busy.
    counted_try: Option<CountedTry>,
    /// The version that is ready here, since when, and whether it is offered.
    ready: Option<(String, Instant, bool)>,
    /// Why this version couldn't be replaced when that was last tried.
    refused: Option<Refused>,
    /// See [`Access`].
    trouble: Arc<Mutex<Option<String>>>,
    ask_of: AskOf,
    /// Why that can't be told.
    unread: Option<String>,
}

/// Which computers are linked, and which of the aims count for each.
type AskOf = fn(&[Target]) -> Result<Vec<(Linked, Vec<Target>)>, String>;

/// What a look at everything comes to.
struct Seeing {
    /// When to look again at the latest.
    again: Duration,
    /// The version that is taking over.
    coming: Option<String>,
    /// Why nothing comes of what somebody wants here, for now.
    stuck: Option<String>,
}

impl Network {
    fn new(
        install: Install,
        running: Tree,
        handle: Handle,
        links: Links,
        heard: Arc<Mutex<Vec<(u64, Heard)>>>,
        ask_of: AskOf,
    ) -> Self {
        Self {
            install,
            running,
            handle,
            links,
            heard,
            sleeps: SleepWatch::new(NAP),
            network: cagents_stage::network(),
            joined: None,
            arrived: false,
            proven: false,
            unfit: None,
            seeded_unfit: None,
            seeded_returned: false,
            asked: None,
            counted_try: None,
            ready: None,
            refused: None,
            trouble: Arc::default(),
            ask_of,
            unread: None,
        }
    }

    /// Populates the update board strictly read-only from local state before
    /// clients waiting on startup are admitted, without acquiring the install
    /// lock, writing to disk, starting switches, or contacting linked computers.
    /// Persistence of rollback/return state happens on the background thread's
    /// first [`Self::step`].
    fn seed_board(&mut self, host: &SharedHost) {
        let line = host.services().supervisor();
        let coming = line
            .wanted()
            .and_then(|program| self.tree(&program))
            .map(|tree| tree.version().to_owned());
        let trial = line.trial();
        let healthy = trial.as_ref().is_some_and(|trial| trial.healthy);
        let proving = trial.is_some() && !healthy;
        let before = trial.and_then(|trial| self.tree(&trial.before));
        let returned = before
            .as_ref()
            .is_some_and(|before| later(before.version(), self.running.version()));
        let mut news = News::default();
        let mut unfit_version = None;
        if line.is_kept()
            && let Some(unfit) = line.unfit()
            && let Some(tree) = self.tree(&unfit.program)
        {
            let version = tree.version().to_owned();
            news.went_back = Some(WentBack {
                version: version.clone(),
                reason: sentence(&unfit.reason),
            });
            unfit_version = Some(version);
            self.seeded_unfit = Some(unfit);
        }
        if returned {
            news.updated = before
                .as_ref()
                .map(|before| before.version().to_owned())
                .filter(|before| before != self.running.version());
            self.seeded_returned = news.updated.is_some();
        }
        let state = self.install.state();
        let checked = has_checked_successfully(&state);
        let skipped = match (
            news.went_back
                .as_ref()
                .filter(|wb| later(&wb.version, self.running.version())),
            skipped_version(&state, self.running.version()),
        ) {
            (Some(wb), Some(existing)) if later(&existing.version, &wb.version) => Some(existing),
            (Some(wb), _) => Some(wb.clone()),
            (None, existing) => existing,
        };
        let mut wanted = state.wanted.map(|wanted| wanted.version);
        if returned {
            wanted = None;
        }
        if let Some(failed) = &unfit_version {
            wanted.take_if(|wanted| !later(wanted, failed));
        }
        let left_version = before.as_ref().filter(|_| returned).map(Tree::version);
        let back = self
            .install
            .before(&self.running)
            .ok()
            .flatten()
            .map(|before| before.version().to_owned())
            .filter(|back| left_version != Some(back.as_str()));
        let seen = Seen {
            running: self.running.version().to_owned(),
            wanted,
            coming,
            on_trial: proving && !returned,
            offer: None,
            nightly: false,
            preparing: self.handle.preparing(),
            checked,
            back,
            skipped,
            trouble: None,
        };
        host.services()
            .update_board()
            .change(|status| seen.show(news, status));
    }

    /// Whether this service took over from an older version and has not yet
    /// proven itself healthy.
    fn is_proving(&self, host: &SharedHost) -> bool {
        let Some(trial) = host.services().supervisor().trial() else {
            return false;
        };
        let returned = self
            .tree(&trial.before)
            .is_some_and(|before| later(before.version(), self.running.version()));
        !trial.healthy && !returned
    }

    fn step(&mut self, host: &SharedHost, now: Instant) -> Seeing {
        self.look_around(now);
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
        let on_trial = trial.is_some();
        // One that is still restoring may yet turn out not to work.
        let startup = host.startup_state();
        let ready = startup == StartupState::Ready;
        let selected = self.is_selected();
        let healthy = trial.as_ref().is_some_and(|trial| trial.healthy);
        // After its trial it takes a moment to be the selected one.
        self.proven = ready && (selected || healthy || (self.proven && trial.is_none()));
        let proving = trial.is_some() && !healthy;
        let before = trial.and_then(|trial| self.tree(&trial.before));
        // One that somebody goes back to has proven itself before.
        let returned = before
            .as_ref()
            .is_some_and(|before| later(before.version(), self.running.version()));
        let mut news = News::default();
        let left = before.as_ref().filter(|_| returned && !self.arrived);
        let settled = left
            .map_or(Ok(()), |left| self.write_down_left(left))
            .and_then(|()| self.write_down_unfit(&line));
        let settled = match settled {
            Ok(went_back) => {
                let already_seeded = self
                    .seeded_unfit
                    .take()
                    .is_some_and(|seeded| Some(&seeded) == self.unfit.as_ref());
                if !already_seeded {
                    news.went_back = went_back;
                }
                true
            }
            Err(error) => {
                tracing::warn!(%error, "can't write down that a version isn't used here");
                false
            }
        };
        if (healthy || returned)
            && settled
            && !std::mem::replace(&mut self.arrived, true)
            && !std::mem::take(&mut self.seeded_returned)
        {
            news.updated = before
                .map(|before| before.version().to_owned())
                .filter(|before| before != self.running.version());
        }

        if let Some(program) = line.take_put_off()
            && let Some(tree) = self.tree(&program)
        {
            self.mark_uncount(&tree);
        }
        self.flush_uncount();

        let mut next = self.next();
        if ready && !selected && settled && coming.is_none() && on_trial {
            let wants_later = self
                .install
                .state()
                .wanted
                .as_ref()
                .is_some_and(|wanted| later(&wanted.version, self.running.version()));
            if wants_later || returned {
                line.keep_now();
            }
        }
        if ready && selected && settled && coming.is_none() {
            self.follow(next.as_deref(), now);
            if let Some(exhausted) = self.go_on(host) {
                next = self.next();
                if news.went_back.is_none() {
                    news.went_back = Some(exhausted);
                }
            }
        } else {
            self.refused = None;
        }
        // It may have just begun.
        let coming = line
            .wanted()
            .and_then(|program| self.tree(&program))
            .map(|tree| tree.version().to_owned());
        let again = match startup {
            StartupState::Restoring { .. } => SHORT_TICK,
            _ if self.refused.as_ref().is_some_and(|refused| refused.retry)
                || matches!(self.counted_try, Some(CountedTry::Uncount(_))) =>
            {
                HELD_UP_TICK
            }
            StartupState::Ready | StartupState::Retained { .. } => TICK,
        };
        let state = self.install.state();
        let wants = state
            .wanted
            .as_ref()
            .is_some_and(|wanted| later(&wanted.version, self.running.version()));
        let trouble = match &startup {
            _ if !wants || coming.is_some() || proving => None,
            StartupState::Restoring { .. } => None,
            StartupState::Retained { detail } => Some(detail.clone()),
            StartupState::Ready if !settled => {
                Some("What it knows about the versions here can't be written down".into())
            }
            StartupState::Ready if !selected && !healthy => Some(ISNT_STARTED.into()),
            StartupState::Ready => self.trouble(),
        };
        self.trouble_cell().clone_from(&trouble);
        self.tell_others(&state, next.as_deref(), now);

        let checked = has_checked_successfully(&state);
        let skipped = skipped_version(&state, self.running.version());
        let offer = self.offer(next.filter(|_| selected), now);
        let nightly = offer.as_deref().is_some_and(|it| state.is_nightly(it));
        let seen = Seen {
            running: self.running.version().to_owned(),
            wanted: state.wanted.map(|wanted| wanted.version),
            coming: coming.clone(),
            on_trial: proving && !returned,
            offer,
            nightly,
            preparing: self.handle.preparing(),
            checked,
            back: self
                .install
                .before(&self.running)
                .ok()
                .flatten()
                .map(|before| before.version().to_owned()),
            skipped,
            trouble,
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
        Seeing {
            again,
            coming,
            stuck,
        }
    }

    /// Why another version couldn't take over, if that stays so.
    fn trouble(&self) -> Option<String> {
        let refused = self.refused.as_ref()?;
        (!refused.retry).then(|| refused.why.clone())
    }

    fn trouble_cell(&self) -> MutexGuard<'_, Option<String>> {
        self.trouble.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Writes down that somebody wants `version` here, unless it runs already,
    /// and on the linked computers. It is `named` if they asked for that very
    /// one. Returns the one that is wanted here now.
    fn press(&mut self, version: &str, named: bool, agent: bool) -> Result<Option<String>, String> {
        let state = self.install.state();
        let is_newer = later(version, self.running.version());
        if is_newer && state.withdrawn.iter().any(|it| it.version == version) {
            return Err(format!("cagents {version} was taken back"));
        }
        let press = uuid::Uuid::new_v4().to_string();
        let state = self
            .install
            .lock()
            .and_then(|lock| {
                let (install, running) = (&self.install, &self.running);
                network::press(install, &lock, running, version, &press, named, agent)
            })
            .map_err(|error| error.to_string())?;
        // A new press starts its own try budget (unless an agent press left an
        // existing wanted entry untouched).
        if state.wanted.as_ref().is_none_or(|wanted| wanted.tries == 0) {
            self.counted_try = None;
        }
        let wanted = state.wanted.map(|wanted| wanted.version);
        Ok(wanted.filter(|wanted| later(wanted, self.running.version())))
    }

    /// Has the version from before take over again, unless whoever asks was
    /// `shown` another one. Returns which one that is.
    fn go_back(&mut self, host: &SharedHost, shown: Option<&str>) -> Result<String, String> {
        let before = self
            .install
            .before(&self.running)
            .map_err(|error| error.to_string())?
            .ok_or("There is no earlier version on this computer to go back to")?;
        let version = before.version().to_owned();
        if shown.is_some_and(|shown| shown != version) {
            return Err(format!(
                "The version to go back to is cagents {version} now"
            ));
        }
        any_version::update(host, Some(before.root())).map_err(|refused| refused.why)?;
        // This one serves until that one is ready, so there is time to say
        // that it isn't to be offered again, here or on the linked computers.
        let refused = self.install.lock().and_then(|lock| {
            let why = went_back_to(&version);
            self.install.refuse(&lock, &self.running, &why, None)?;
            // Nor is a later one that somebody still waited for.
            self.install.update_state(&lock, |state| {
                state.wanted = None;
                state.targets.clear();
            })
        });
        if let Err(error) = refused {
            tracing::warn!(%error, "the version that somebody goes back from will be offered again");
        }
        Ok(version)
    }

    /// Has the linked computers called at once if this one slept or joined
    /// another network since the last step.
    fn look_around(&mut self, now: Instant) {
        let before = std::mem::replace(&mut self.network, cagents_stage::network());
        if self.sleeps.slept().is_some() {
            self.links.wake(now);
        } else if self.network != before
            && self.network != 0
            && self
                .joined
                .is_none_or(|joined| now.duration_since(joined) >= JOINS)
        {
            self.joined = Some(now);
            self.links.try_again(now);
        }
    }

    /// The version that can take over from this one at once.
    fn next(&self) -> Option<String> {
        let next = self.install.next().ok().flatten()?;
        (next.name() != self.running.name()).then(|| next.version().to_owned())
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

    /// Remembers that somebody went back from `left` to this version. That one
    /// did so too, but forgot it if its first minute ended just then.
    fn write_down_left(&self, left: &Tree) -> crate::install::Result<()> {
        let failed = self.install.state().failed;
        if failed
            .iter()
            .any(|it| it.tree == left.name() && it.retry.is_none())
        {
            return Ok(());
        }
        let why = went_back_to(self.running.version());
        let lock = self.install.lock()?;
        self.install.refuse(&lock, left, &why, None)?;
        self.install
            .update_state(&lock, |state| state.wanted = None)
            .map(drop)
    }

    /// Remembers that a version didn't work in this one's place, so that it
    /// isn't tried again before somebody asks for it. Returns it the first
    /// time.
    fn write_down_unfit(
        &mut self,
        line: &supervisor::Line,
    ) -> crate::install::Result<Option<WentBack>> {
        let unfit = line.unfit();
        // Where nobody starts another version, none is at fault for that. It
        // is tried once this computer's service has started anew.
        if unfit == self.unfit || !line.is_kept() {
            return Ok(None);
        }
        let mut went_back = None;
        if let Some(unfit) = &unfit
            && let Some(tree) = self.tree(&unfit.program)
        {
            let reason = sentence(&unfit.reason);
            let lock = self.install.lock()?;
            self.install.refuse(&lock, &tree, &reason, None)?;
            let running = self.running.name();
            self.install.update_state(&lock, |state| {
                // Somebody may have been on the way back from this one, which
                // is what works now.
                state.failed.retain(|failed| failed.tree != running);
                // It may have been a later one than somebody asked for.
                state
                    .wanted
                    .take_if(|wanted| !later(&wanted.version, tree.version()));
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
    fn follow(&self, next: Option<&str>, now: Instant) {
        let Some(next) = next else {
            return;
        };
        let follows = |state: &State, there: &network::Status| {
            state.wanted.is_none() && network::follows(state, next, there)
        };
        let state = self.install.state();
        let mut theirs = self.links.theirs(now);
        let Some((name, there)) = theirs.find(|(_, there)| follows(&state, there)) else {
            return;
        };
        let wanted = self.install.lock().and_then(|lock| {
            self.install.update_state(&lock, |state| {
                // Somebody may have asked for one just now.
                if follows(state, there) {
                    state.want(Wanted {
                        version: next.to_owned(),
                        by: Some(name.to_owned()),
                        ..Wanted::default()
                    });
                }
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

    /// Marks the active counted try for `tree` to be undone (or clears it if it
    /// did not increment `wanted.tries` on disk).
    fn mark_uncount(&mut self, tree: &Tree) {
        let Some(current) = self.counted_try.take() else {
            return;
        };
        match current {
            CountedTry::Active { name, incremented } if name == tree.name() => {
                if incremented {
                    self.counted_try = Some(CountedTry::Uncount(Box::new(tree.clone())));
                }
            }
            other => self.counted_try = Some(other),
        }
    }

    /// Completes any pending put-off uncount on disk. Keeps retrying on
    /// `Error::Busy` so a concurrent installer lock never drops the uncount.
    fn flush_uncount(&mut self) {
        let Some(CountedTry::Uncount(tree)) = &self.counted_try else {
            return;
        };
        let tree = tree.as_ref().clone();
        match self
            .install
            .lock()
            .and_then(|lock| self.install.uncount_try(&lock, &tree))
        {
            Ok(()) => self.counted_try = None,
            Err(crate::install::Error::Busy) => {}
            Err(error) => {
                tracing::warn!(%error, version = tree.version(), "can't uncount a put-off switch try");
                self.counted_try = None;
            }
        }
    }

    /// Records one automatic switch attempt for `tree` on disk so that any
    /// unexpected loop across restarts stops after [`MAX_SWITCH_TRIES`].
    fn record_try(&mut self, host: &SharedHost, tree: &Tree) -> TryOutcome {
        match &self.counted_try {
            Some(CountedTry::Active { name, .. }) if name == tree.name() => {
                return TryOutcome::Allowed;
            }
            Some(CountedTry::Uncount(pending)) if pending.name() == tree.name() => {
                // The prior put-off try is still counted on disk (install lock
                // was busy when we tried to uncount); reuse it without counting
                // a second try.
                self.counted_try = Some(CountedTry::Active {
                    name: tree.name().to_owned(),
                    incremented: true,
                });
                return TryOutcome::Allowed;
            }
            _ => {}
        }
        if host
            .services()
            .supervisor()
            .is_excused(&tree.program("cagentsd"))
        {
            self.counted_try = Some(CountedTry::Active {
                name: tree.name().to_owned(),
                incremented: false,
            });
            return TryOutcome::Allowed;
        }
        let seen_tries = self
            .install
            .state()
            .wanted
            .as_ref()
            .filter(|wanted| !later(&wanted.version, tree.version()))
            .map(|wanted| wanted.tries);
        let Some(seen_tries) = seen_tries else {
            return TryOutcome::Allowed;
        };
        let reason = too_many_tries(tree.version());
        match self.install.lock().and_then(|lock| {
            self.install
                .count_try(&lock, tree, MAX_SWITCH_TRIES, Some(&reason))
        }) {
            Ok(true) => {
                self.counted_try = Some(CountedTry::Active {
                    name: tree.name().to_owned(),
                    incremented: true,
                });
                TryOutcome::Allowed
            }
            Ok(false) => TryOutcome::Exhausted,
            Err(crate::install::Error::Busy) => TryOutcome::Busy,
            Err(error) => {
                tracing::warn!(%error, version = tree.version(), "can't write down that this version is being tried");
                if seen_tries >= MAX_SWITCH_TRIES {
                    TryOutcome::Exhausted
                } else if seen_tries == 0 {
                    // Nothing on disk stops a healthy first switch on a full disk.
                    self.counted_try = Some(CountedTry::Active {
                        name: tree.name().to_owned(),
                        incremented: false,
                    });
                    TryOutcome::Allowed
                } else {
                    TryOutcome::Busy
                }
            }
        }
    }

    /// Goes on to the version that somebody wants here, or gets it ready.
    /// Returns a [`WentBack`] notice if automatic retries were exhausted.
    fn go_on(&mut self, host: &SharedHost) -> Option<WentBack> {
        let refused = match network::own(&self.install, &self.running) {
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
            Ok(Own::Update(tree)) => {
                // Check synchronous blockers (installer holding the launch
                // fence, startup/shutdown, incompatible windows) before
                // counting a try so a put-off update never spends a try.
                if let Err(refused) = any_version::can_update(host, Some(tree.root())) {
                    if self.refused.as_ref() != Some(&refused) {
                        tracing::info!(why = refused.why, "another version can't take over yet");
                    }
                    Some(refused)
                } else {
                    match self.record_try(host, &tree) {
                        TryOutcome::Allowed => match any_version::update(host, Some(tree.root())) {
                            Ok(()) => {
                                tracing::info!(
                                    version = tree.version(),
                                    "another version takes over"
                                );
                                // It may fail for the same reason as the last time.
                                self.unfit = None;
                                None
                            }
                            Err(refused) => {
                                self.mark_uncount(&tree);
                                self.flush_uncount();
                                if self.refused.as_ref() != Some(&refused) {
                                    tracing::info!(
                                        why = refused.why,
                                        "another version can't take over yet"
                                    );
                                }
                                Some(refused)
                            }
                        },
                        TryOutcome::Busy => Some(Refused {
                            why: "another update operation is busy".into(),
                            retry: true,
                            reason: None,
                        }),
                        TryOutcome::Exhausted => {
                            tracing::warn!(
                                version = tree.version(),
                                "stopping automatic retries after too many tries"
                            );
                            self.counted_try = None;
                            self.refused = None;
                            return Some(WentBack {
                                version: tree.version().to_owned(),
                                reason: too_many_tries(tree.version()),
                            });
                        }
                    }
                }
            }
            Err(error) => {
                tracing::warn!(%error, "can't tell what is wanted here");
                None
            }
        };
        self.refused = refused;
        None
    }

    /// Has the linked computers get ready, and go on once this version has
    /// proven itself here.
    fn tell_others(&mut self, state: &State, next: Option<&str>, now: Instant) {
        let running = self.running.version();
        let aims = network::aims(state, running, self.proven, next);
        let asked = (self.ask_of)(&aims);
        // Without a list nobody is let off, and no press is over.
        let unread = asked.as_ref().err().cloned();
        if let Ok(asked) = asked {
            self.links.aim(asked, now);
        }
        self.links.tick(now, device::last_reached);
        if unread != self.unread {
            if let Some(error) = &unread {
                tracing::warn!(%error, "the linked computers are left as they are");
            }
            self.unread.clone_from(&unread);
        }

        if unread.is_some() {
            return;
        }
        for target in &state.targets {
            let told = network::is_told(target, &aims) && self.links.finished();
            if !told && !network::is_stale(target, state, running) {
                continue;
            }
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

/// The linked computers, and which of `aims` counts for each.
fn asked_of_each(aims: &[Target]) -> Result<Vec<(Linked, Vec<Target>)>, String> {
    let linked = device::linked().map_err(|error| error.to_string())?;
    // An agent may use only those computers a person allowed it.
    let allowed = if aims.iter().any(|aim| aim.agent && aim.press.is_some()) {
        super::device_trust::allowed_links().map_err(|error| error.to_string())?
    } else {
        Default::default()
    };
    let asked = |linked: Linked| {
        let aims = network::aims_for(allowed.contains_key(&linked.device.name), aims);
        (linked, aims)
    };
    Ok(linked.into_iter().map(asked).collect())
}

fn went_back_to(version: &str) -> String {
    format!("Somebody went back to {version}")
}

/// What is said once.
#[derive(Default)]
struct News {
    /// The version this one took over from.
    updated: Option<String>,
    went_back: Option<WentBack>,
}

enum TryOutcome {
    Allowed,
    Busy,
    Exhausted,
}

enum CountedTry {
    Active { name: String, incremented: bool },
    Uncount(Box<Tree>),
}

/// Whether this installation has ever completed an update check without an
/// error (including a previous successful check preserved across a later
/// offline attempt).
fn has_checked_successfully(state: &State) -> bool {
    state
        .checked
        .as_ref()
        .is_some_and(|checked| checked.error.is_none() || checked.version.is_some())
}

/// The newest later version refused permanently here, if any.
fn skipped_version(state: &State, running: &str) -> Option<WentBack> {
    let mut best: Option<&crate::install::Failed> = None;
    for failed in &state.failed {
        if failed.retry.is_some() || !later(&failed.version, running) {
            continue;
        }
        let newer = best.is_none_or(|current| {
            later(&failed.version, &current.version)
                || (failed.version == current.version && failed.at >= current.at)
        });
        if newer {
            best = Some(failed);
        }
    }
    best.map(|failed| WentBack {
        version: failed.version.clone(),
        reason: sentence(&failed.reason),
    })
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
    /// Whether everybody is offered an older one than `offer`.
    nightly: bool,
    preparing: Option<Preparing>,
    /// Whether this installation has ever checked for updates successfully.
    checked: bool,
    back: Option<String>,
    /// The newest later version skipped permanently here, if any.
    skipped: Option<WentBack>,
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
        here.checking = self
            .preparing
            .as_ref()
            .is_some_and(|it| it.state == Preparing::LOOKING && it.version.is_none() && goes_on);
        here.offline = self
            .preparing
            .as_ref()
            .is_some_and(|it| it.state == Preparing::OFFLINE && !self.checked && wanted.is_none());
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
                nightly: self.nightly,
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
        here.skipped = self.skipped.filter(|it| {
            later(&it.version, &self.running)
                && here.updating.is_none()
                && !status
                    .offer
                    .as_ref()
                    .is_some_and(|other| later(&other.version, &it.version))
        });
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
/// that it wasn't a person. Nothing begins any more once `given_up`, as finding
/// the newest one can outlast whoever asked. None if this service can't be
/// replaced while it runs, so that somebody else has to do it.
pub(in crate::host) fn press(
    host: &SharedHost,
    version: Option<&str>,
    agent: bool,
    given_up: impl Fn() -> bool,
) -> Option<Answer> {
    let network = host.services().network().network.upgrade()?;
    if !host.services().supervisor().is_kept() {
        return None;
    }
    Some(match go_to(host, &network, version, agent, given_up) {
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
    given_up: impl Fn() -> bool,
) -> Result<Option<String>, String> {
    let (handle, running, mut selected) = {
        let network = lock(network);
        let running = network.running.version().to_owned();
        (network.handle.clone(), running, network.is_selected())
    };
    let line = host.services().supervisor();
    if version.is_none() && !selected && line.trial().is_some() && line.wanted().is_none() {
        selected = wait_until_selected(host, network, &handle, &given_up)?;
    }
    // Nobody looks for a newer one before that.
    let unready = (!selected).then(|| match host.services().supervisor().trial() {
        Some(_) => "This version has only just taken over. Try again in a minute",
        None => ISNT_STARTED,
    });
    let named = version.is_some();
    let version = match version {
        Some(version) if !cagents_stage::is_version(version) => {
            return Err(format!("{version:?} is not a version of cagents"));
        }
        Some(version) => version.to_owned(),
        // It may have to look first, for which nobody else waits. If there is
        // nothing newer, the linked computers may still be behind.
        None => newest(&handle, unready)?.unwrap_or_else(|| running.clone()),
    };
    if later(&running, &version) {
        return Err(format!(
            "cagents {version} is older than {running}, which runs here"
        ));
    }
    if given_up() {
        return Err("Nobody waits for the update any more".into());
    }
    let mut network = lock(network);
    let wanted = network.press(&version, named, agent)?;
    let seeing = network.step(host, Instant::now());
    let proving = network.is_proving(host);
    drop(network);
    // Whatever that began goes on from here.
    handle.changed().notify();
    let Some(wanted) = wanted.filter(|_| later(&version, &running)) else {
        return Ok((version == running && proving).then_some(running));
    };
    if let Some(why) = seeing.stuck {
        return Err(why);
    }
    // A later one may have been ready, and whoever asked waits for the one
    // that comes.
    let instead = seeing.coming.filter(|coming| later(coming, &wanted));
    Ok(Some(instead.unwrap_or(wanted)))
}

/// Finishes an active trial early so an unnamed update press during the first
/// minute moves `current` first and then looks for a newer version.
fn wait_until_selected(
    host: &SharedHost,
    network: &Mutex<Network>,
    handle: &Handle,
    given_up: &impl Fn() -> bool,
) -> Result<bool, String> {
    let line = host.services().supervisor();
    line.keep_now();
    let until = Instant::now() + LOOKING;
    loop {
        if lock(network).is_selected() {
            return Ok(true);
        }
        if given_up() {
            return Err("Nobody waits for the update any more".into());
        }
        if (line.trial().is_none() && !line.is_kept()) || line.wanted().is_some() {
            return Ok(false);
        }
        let Some(observed) = handle.changed().generation() else {
            return Err("The background service is stopping".into());
        };
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(false);
        }
        handle.changed().wait(observed, Some(left.min(SHORT_TICK)));
    }
}

/// The newest version there is, unless it runs already. `unready` says why
/// nothing is looked for.
fn newest(handle: &Handle, unready: Option<&str>) -> Result<Option<String>, String> {
    if let Some(next) = handle.next() {
        return Ok(Some(next.version));
    }
    // Don't reset an ongoing fetch/verify/try-out whose version is already known.
    if let Some(preparing) = handle.preparing()
        && preparing.why.is_none()
        && matches!(
            preparing.state.as_str(),
            Preparing::FETCHING | Preparing::VERIFYING | Preparing::TRYING
        )
        && let Some(version) = preparing.version
    {
        return Ok(Some(version));
    }
    if let Some(why) = unready {
        return Err(why.into());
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

/// Why this service doesn't go on to the version that is wanted here.
pub(in crate::host) fn trouble(host: &SharedHost) -> Option<String> {
    let trouble = host.services().network().trouble;
    let trouble = trouble.lock().unwrap_or_else(PoisonError::into_inner);
    trouble.clone()
}

/// Somebody wants the version from before back on this computer, which was
/// `shown` to them as that one if they saw any.
pub(in crate::host) fn back(host: &SharedHost, shown: Option<&str>) -> Answer {
    let Some(network) = host.services().network().network.upgrade() else {
        return Answer::Failed(UNMANAGED.into());
    };
    let mut network = lock(&network);
    match network.go_back(host, shown) {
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

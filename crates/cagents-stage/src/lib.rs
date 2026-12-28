//! Gets the next version of cagents ready in the background: finds it,
//! fetches what is not here yet, builds a complete copy beside the running
//! one and verifies every byte.
//!
//! Nothing here touches what runs. It can be killed at any moment and goes on
//! from there the next time: finished files stay, and an unfinished download
//! continues where it stopped.

mod build;
mod feed;
mod fetch;
mod frame;
mod network;
mod offer;
mod schedule;

pub use feed::{Feed, Release};
pub use fetch::{Fetch, FetchError, Folder, Web};
pub use network::network;
pub use offer::{BACK, TRY_OUT, forget_copies, let_others_go_first};
pub use schedule::{Looked, Schedule};

use cagents_install::{Checked, Install, Staged, State, Tree, Withdrawn};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Another one is at it already.
    #[error("the next version is being prepared already")]
    Busy,
    /// Its publisher took it back, or never offered it to this computer.
    #[error("cagents {version} is not offered at the moment")]
    Gone { version: String },
    #[error("the next version needs {} more free disk space", space_needed(*missing))]
    Space { missing: u64 },
    #[error(transparent)]
    Fetch(#[from] FetchError),
    #[error(transparent)]
    Install(#[from] cagents_install::Error),
    /// The bytes that arrive are not the ones that were published, however
    /// often they are asked for.
    #[error("what the server sends for cagents {version} is not what was published")]
    Spoiled { tree: String, version: String },
    /// It is here, but it does not work here.
    #[error("{reason}")]
    Unfit {
        version: String,
        reason: String,
        detail: String,
    },
    #[error("{0}")]
    Invalid(String),
}

impl Error {
    /// Whether it is only the network that is missing.
    pub fn offline(&self) -> bool {
        matches!(self, Self::Fetch(error) if error.may_pass())
    }

    /// One sentence for a person. What exactly went wrong is for us.
    fn reason(&self) -> String {
        match self {
            Self::Fetch(error) if error.may_pass() => {
                "the server with the new versions cannot be reached".into()
            }
            Self::Fetch(_) => "the server with the new versions gave no usable answer".into(),
            Self::Install(_) | Self::Invalid(_) => "the new version could not be prepared".into(),
            Self::Busy
            | Self::Gone { .. }
            | Self::Space { .. }
            | Self::Spoiled { .. }
            | Self::Unfit { .. } => self.to_string(),
        }
    }

    fn detail(&self) -> String {
        match self {
            Self::Unfit { detail, .. } => detail.clone(),
            error => error.to_string(),
        }
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

fn space_needed(bytes: u64) -> String {
    let mb = bytes.div_ceil(1_000_000).max(1);
    if mb < 1_000 {
        return format!("{mb} MB");
    }
    let tenths = mb.div_ceil(100);
    let (whole, frac) = (tenths / 10, tenths % 10);
    if frac == 0 {
        format!("{whole} GB")
    } else {
        format!("{whole}.{frac} GB")
    }
}

fn failed(what: &Path, error: &io::Error) -> Error {
    Error::Invalid(format!("{}: {error}", what.display()))
}

/// What the service and whoever else watches are told, one line of JSON each.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// There is a newer version, and `size` bytes of it are not here yet.
    Found {
        version: String,
        size: u64,
    },
    Fetching {
        version: String,
        received: u64,
        size: u64,
    },
    Verifying {
        version: String,
    },
    Trying {
        version: String,
    },
    /// `version` is offered, and lies in the folder `tree`.
    Ready {
        version: String,
        tree: PathBuf,
    },
    /// There is nothing newer.
    Current,
    /// Another one is at it, or the version that runs has not proven itself
    /// yet.
    Busy,
    /// The network is missing. Worth another try soon.
    Offline {
        reason: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        detail: String,
        /// For how many seconds the server wants to be left alone.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pause: Option<u64>,
    },
    Failed {
        reason: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        detail: String,
    },
    /// What another version says.
    #[serde(other, skip_serializing)]
    Unknown,
}

impl Event {
    /// How an attempt ended.
    pub fn of(outcome: Result<Option<Tree>>) -> Self {
        match outcome {
            Ok(Some(tree)) => Self::Ready {
                version: tree.version().to_owned(),
                tree: tree.root().to_owned(),
            },
            Ok(None) => Self::Current,
            Err(Error::Busy | Error::Install(cagents_install::Error::Busy)) => Self::Busy,
            Err(error) if error.offline() => Self::Offline {
                reason: error.reason(),
                detail: error.detail(),
                pause: match error {
                    Error::Fetch(FetchError::Refused { retry_after, .. }) => {
                        retry_after.map(|pause| pause.as_secs())
                    }
                    _ => None,
                },
            },
            Err(error) => Self::Failed {
                reason: error.reason(),
                detail: error.detail(),
            },
        }
    }
}

/// Prepares versions for one installation.
pub struct Stager<'a> {
    pub install: &'a Install,
    pub feed: &'a Feed,
    /// Without the window and its parts, for a computer without a screen.
    pub base_only: bool,
    /// A version to get ready before others, also one that is not offered to
    /// everybody yet. Nobody asked to run it, so one that did not work here
    /// stays refused.
    pub first: Option<&'a str>,
    /// Whether this computer also takes nightlies, which are not offered to
    /// everybody.
    pub early: bool,
}

/// How often a request is made again without a byte of progress in between.
const ATTEMPTS: u32 = 6;
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(60);

const PAUSE: fn(Duration) = if cfg!(test) { |_| () } else { thread::sleep };

/// Held by the one attempt that is going on.
struct Only {
    file: File,
}

impl Drop for Only {
    /// Closing the file is not enough: a program that another thread is
    /// starting has it open as well until it runs.
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Counts failures in a row and waits longer after each.
struct Patience {
    attempts: u32,
    failures: u32,
    longest: Duration,
}

impl Default for Patience {
    fn default() -> Self {
        Self {
            attempts: ATTEMPTS,
            failures: 0,
            longest: LONGEST_PAUSE,
        }
    }
}

impl Patience {
    /// For somebody who can go on without an answer.
    fn none() -> Self {
        Self {
            attempts: 1,
            ..Self::default()
        }
    }

    /// For what is good to know, but not worth a wait: once more, a moment
    /// later.
    fn little() -> Self {
        Self {
            attempts: 2,
            longest: FIRST_PAUSE,
            ..Self::default()
        }
    }

    fn progress(&mut self) {
        self.failures = 0;
    }

    /// Returns once it is time to try again, or gives the error back.
    fn after(&mut self, error: FetchError) -> Result<(), FetchError> {
        self.failures += 1;
        if !error.may_pass() || self.failures >= self.attempts {
            return Err(error);
        }
        let mut pause = FIRST_PAUSE * 2_u32.pow(self.failures - 1);
        if let FetchError::Refused {
            retry_after: Some(asked),
            ..
        } = &error
        {
            // One that asks for more than this is asked again the next time
            // the service looks.
            if *asked > self.longest {
                return Err(error);
            }
            pause = pause.max(*asked);
        }
        PAUSE(pause);
        Ok(())
    }

    fn persist<T>(&mut self, mut step: impl FnMut() -> Result<T, FetchError>) -> Result<T> {
        loop {
            match step() {
                Ok(done) => {
                    self.progress();
                    return Ok(done);
                }
                Err(error) => self.after(error)?,
            }
        }
    }
}

impl Stager<'_> {
    /// Looks for a newer version than the selected one and, if there is one,
    /// returns it complete and verified. Returns `None` when there is nothing
    /// newer that can be used here.
    fn prepare(&self, _: &Only, report: &mut dyn FnMut(Event)) -> Result<Option<Tree>> {
        let mut version = None;
        let prepared = self.look(&mut version, report);
        let error = prepared.as_ref().err().map(ToString::to_string);
        let recorded = self.install.lock().and_then(|lock| {
            self.install.update_state(&lock, |state| {
                // What was offered last still tells more than nothing does.
                let before = state.checked.take().filter(|_| error.is_some());
                state.checked = Some(Checked {
                    at: now(),
                    version: version.or(before.and_then(|before| before.version)),
                    error,
                });
            })
        });
        let tree = prepared?;
        recorded?;
        Ok(tree)
    }

    /// The version to go to from here, complete. `latest` becomes the one
    /// everybody is offered as soon as that is known.
    fn look(
        &self,
        latest: &mut Option<String>,
        report: &mut dyn FnMut(Event),
    ) -> Result<Option<Tree>> {
        let install = self.install;
        let current = install.current()?;
        let mut patience = Patience::default();
        *latest = patience.persist(|| self.feed.latest())?;
        let Some(latest) = latest.clone() else {
            return Ok(None);
        };
        let state = self.read_status(&mut patience)?;
        // With a limit of its own, so that it takes nothing from what follows.
        let state = self.read_nightly(state, &mut Patience::little());
        // Somebody pressed a button, here or on another computer, that named
        // the version offered then. Should it be taken back meanwhile, their
        // press does not bring it here all the same.
        let (wanted, gone) = match &state.wanted {
            Some(wanted) if !self.offered(&state, &wanted.version, &latest) => (None, Some(wanted)),
            wanted => (wanted.as_ref(), None),
        };
        {
            let lock = install.lock()?;
            // What replaces it may take hours to get here.
            self.take_back(&lock, &state, Some(&latest))?;
            if let Some(gone) = gone {
                self.forget(&lock, gone)?;
            }
        }
        let wanted = wanted.map(|wanted| (wanted.version.clone(), wanted.named));
        let mut unusable = gone.map(|gone| Error::Gone {
            version: gone.version.clone(),
        });
        let ahead = |version: &String| newer(version, &latest).unwrap_or(false);
        let candidate = state
            .candidate
            .clone()
            .filter(|version| self.early && ahead(version) && self.nightly_up_to(&state, version));
        // What is ready because somebody asked for that very version stays,
        // until everybody is offered something newer.
        let ready = state.staged.filter(|staged| staged.asked);
        let ready = ready.map(|staged| staged.version).filter(ahead);
        let first = wanted
            .map(|(version, named)| {
                let asked = named || self.first == Some(version.as_str());
                (version, asked)
            })
            .into_iter()
            .chain(self.first.map(|version| (version.to_owned(), true)))
            .chain(ready.map(|version| (version, true)))
            .chain(candidate.map(|version| (version, false)));
        let withdrawn = &state.withdrawn;
        for (version, asked) in first {
            if version == latest {
                break;
            }
            match self.ready(&version, asked, &current, withdrawn, &mut patience, report) {
                Ok(None) | Err(Error::Fetch(FetchError::Missing(_))) => {}
                Err(error @ Error::Install(cagents_install::Error::Busy)) => return Err(error),
                // It must not keep everybody from the versions after it.
                Err(error @ (Error::Fetch(_) | Error::Invalid(_) | Error::Install(_)))
                    if !error.offline() =>
                {
                    tracing::warn!(%error, version, "a version somebody asked for is unusable");
                    unusable.get_or_insert(error);
                }
                ready => return ready,
            }
        }
        match (
            self.ready(&latest, false, &current, withdrawn, &mut patience, report)?,
            unusable,
        ) {
            (None, Some(error)) => Err(error),
            (ready, _) => Ok(ready),
        }
    }

    /// Returns `version` complete, or `None` if it is not one to go to from
    /// `current`. `asked` if somebody wants this very one.
    fn ready(
        &self,
        version: &str,
        asked: bool,
        current: &Tree,
        withdrawn: &[Withdrawn],
        patience: &mut Patience,
        report: &mut dyn FnMut(Event),
    ) -> Result<Option<Tree>> {
        let install = self.install;
        let mut state = install.state();
        // Also if that could not be written down.
        state.withdrawn = withdrawn.to_vec();
        if !newer(version, current.version())? || state.refuses("", version) {
            return Ok(None);
        }
        if let Some(next) = install.next()?
            && next.version() == version
            && next.complete().is_ok()
        {
            if asked {
                self.staged(&next, true)?;
            }
            return Ok(Some(next));
        }
        let release = self.feed.release(version, patience)?;
        let name = release.list.tree_name(&release.bytes, self.base_only);
        // The release may lead to an older one first.
        if !newer(&release.list.version, current.version())?
            || state.refuses(&name, &release.list.version)
        {
            return Ok(None);
        }
        let tree = match install.tree(&name) {
            Ok(tree) if tree.complete().is_ok() => tree,
            _ => build::Build::new(self, &release, name)?.run(report, patience)?,
        };
        self.staged(&tree, asked)?;
        Ok(Some(tree))
    }

    /// Remembers that `tree` is here, complete.
    fn staged(&self, tree: &Tree, asked: bool) -> Result<()> {
        let lock = self.install.lock()?;
        self.install.update_state(&lock, |state| {
            let before = state.staged.take_if(|staged| staged.tree == tree.name());
            state.staged = Some(Staged {
                tree: tree.name().to_owned(),
                version: tree.version().to_owned(),
                verified: true,
                tried: before.as_ref().is_some_and(|before| before.tried),
                asked: asked || before.is_some_and(|before| before.asked),
            });
        })?;
        Ok(())
    }

    /// Whether `version` may be offered while `latest` is what everybody is
    /// offered: making an older release the latest again takes back the ones
    /// after it.
    fn offered(&self, state: &State, version: &str, latest: &str) -> bool {
        let asked = || {
            let (staged, wanted) = (state.staged.as_ref(), state.wanted.as_ref());
            staged.is_some_and(|staged| staged.version == version && staged.asked)
                || wanted.is_some_and(|wanted| wanted.version == version && wanted.named)
        };
        !state.withdrawn.iter().any(|it| it.version == version)
            && (!newer(version, latest).unwrap_or(false)
                || self.first == Some(version)
                || asked()
                || (self.early && self.nightly_up_to(state, version)))
    }

    /// Whether `version` is not newer than the nightly that is offered, nor
    /// withheld. As with the releases for everybody, a newer one takes nothing
    /// back by itself.
    fn nightly_up_to(&self, state: &State, version: &str) -> bool {
        let named = state.candidate.as_deref();
        // One from before the last that was withheld can be offered again.
        let withheld = state.withheld.as_deref().is_some_and(|withheld| {
            version == withheld
                || (named != Some(version) && !newer(version, withheld).unwrap_or(false))
        });
        !withheld && named.is_some_and(|named| newer(version, named).is_ok_and(|newer| !newer))
    }

    /// Why `tree` is not offered any more, as far as one look can tell; `None`
    /// if it still is. For a version that is about to take over: it was offered
    /// some time ago.
    pub fn taken_back(&self, tree: &Tree) -> Result<Option<String>> {
        // Going back to the selected or previous version stays allowed even if
        // that release was later withdrawn or superseded.
        let is_selected = self
            .install
            .current()
            .is_ok_and(|current| current.name() == tree.name());
        let is_previous = self
            .install
            .previous()
            .ok()
            .flatten()
            .is_some_and(|previous| previous.name() == tree.name());
        if is_selected || is_previous {
            return Ok(None);
        }
        let version = tree.version();
        let withdrawn_reason = |state: &State| {
            state
                .withdrawn
                .iter()
                .find(|it| it.version == version)
                .map(|it| format!("cagents {version} was taken back: {}", it.reason))
        };
        let mut patience = Patience::none();
        let state = match self.read_status(&mut patience) {
            Ok(state) => state,
            Err(error) => {
                // While offline, honor what an earlier look already recorded.
                if let Some(reason) = withdrawn_reason(&self.install.state()) {
                    return Ok(Some(reason));
                }
                return Err(error);
            }
        };
        if let Some(reason) = withdrawn_reason(&state) {
            return Ok(Some(reason));
        }
        let latest = patience.persist(|| self.feed.latest())?;
        let ahead = |latest: &String| newer(version, latest).unwrap_or(false);
        // Whoever asks does not wait long, and only a nightly needs this.
        let state = if latest.as_ref().is_some_and(ahead) {
            self.read_nightly(state, &mut patience)
        } else {
            state
        };
        Ok(latest
            .filter(|latest| !self.offered(&state, version, latest))
            .map(|_| {
                let version = version.to_owned();
                Error::Gone { version }.to_string()
            }))
    }

    /// Everything known about the versions, with what the publisher says about
    /// them now. Without a word from them, what they said before stands.
    fn read_status(&self, patience: &mut Patience) -> Result<State> {
        let Some(status) = self.feed.status(patience)? else {
            return Ok(self.install.state());
        };
        Ok(self.note(self.install.state(), |state| {
            // Somebody else may have read a newer one meanwhile.
            if status.age() > (state.status_turn, state.status_number) {
                (state.status_turn, state.status_number) = status.age();
                state.withdrawn = status.withdrawn(self.feed.target);
            }
        }))
    }

    /// What is `known`, with the nightly that is offered now, if this computer
    /// takes them. Unless that can be read, what was said before stands.
    fn read_nightly(&self, known: State, patience: &mut Patience) -> State {
        let nightly = self.early.then(|| self.feed.nightly(patience)).flatten();
        self.note(known, |state| {
            if let Some(nightly) = &nightly {
                state.candidate = Some(nightly.version.clone());
                state.withheld.clone_from(&nightly.withheld);
            }
        })
    }

    /// Remembers what the publisher says, and returns it with all that is `known`.
    fn note(&self, known: State, note: impl Fn(&mut State)) -> State {
        let mut state = known.clone();
        note(&mut state);
        if state == known {
            return state;
        }
        let noted = self.install.lock().and_then(|lock| {
            self.install.update_state(&lock, |state| {
                // What was taken back may not have been written down before.
                let age = (known.status_turn, known.status_number);
                if age > (state.status_turn, state.status_number) {
                    (state.status_turn, state.status_number) = age;
                    state.withdrawn.clone_from(&known.withdrawn);
                }
                note(state);
            })
        });
        noted.unwrap_or_else(|error| {
            // It counts now, also if the disk is full.
            tracing::warn!(%error, "could not remember what became of the releases");
            state
        })
    }
}

/// Keeps every other attempt out until it is dropped.
fn only_one(install: &Install) -> Result<Only> {
    let incoming = install.incoming();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&incoming)
        .map_err(|error| failed(&incoming, &error))?;
    let path = incoming.join(".lock");
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .map_err(|error| failed(&path, &error))?;
    match file.try_lock() {
        Ok(()) => Ok(Only { file }),
        Err(fs::TryLockError::WouldBlock) => Err(Error::Busy),
        Err(fs::TryLockError::Error(error)) => Err(failed(&path, &error)),
    }
}

/// Whether `text` is how cagents writes a version.
pub fn is_version(text: &str) -> bool {
    Version::parse(text).is_ok_and(|version| version.to_string() == text)
}

/// Whether version `one` comes after `other`.
pub fn newer(one: &str, other: &str) -> Result<bool> {
    let parse = |text: &str| {
        Version::parse(text)
            .map_err(|_| Error::Invalid(format!("{text:?} is not a version of cagents")))
    };
    // What a local build adds after `+` says nothing about its age.
    Ok(parse(one)?.cmp_precedence(&parse(other)?).is_gt())
}

/// Makes an attempt to offer the newest version and says how it goes, one line
/// of JSON for each event. Returns the last one.
pub fn narrate(stager: &Stager<'_>, out: &mut dyn Write) -> Event {
    let last = Event::of(stager.offer(&mut |event| say(out, &event)));
    say(out, &last);
    last
}

/// Says one event as one line of JSON.
pub fn say(out: &mut dyn Write, event: &Event) {
    if let Ok(line) = serde_json::to_string(event) {
        // Nobody may be listening any more, which is no reason to stop.
        let _ = writeln!(out, "{line}").and_then(|()| out.flush());
    }
}

/// Seconds since 1970.
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn space_needed_formats_megabytes_and_gigabytes_cleanly() {
        assert_eq!(space_needed(0), "1 MB");
        assert_eq!(space_needed(1), "1 MB");
        assert_eq!(space_needed(500_000), "1 MB");
        assert_eq!(space_needed(1_000_000), "1 MB");
        assert_eq!(space_needed(300_000_000), "300 MB");
        assert_eq!(space_needed(999_000_000), "999 MB");
        assert_eq!(space_needed(1_000_000_000), "1 GB");
        assert_eq!(space_needed(1_000_000_001), "1.1 GB");
        assert_eq!(space_needed(1_450_000_000), "1.5 GB");
        assert_eq!(space_needed(1_500_000_000), "1.5 GB");
        assert_eq!(space_needed(1_950_000_000), "2 GB");
        assert_eq!(space_needed(2_000_000_000), "2 GB");
        assert_eq!(space_needed(3_000_000_000), "3 GB");
    }

    #[test]
    fn space_error_reads_plainly_in_mb_or_gb() {
        assert_eq!(
            Error::Space {
                missing: 300_000_000
            }
            .to_string(),
            "the next version needs 300 MB more free disk space"
        );
        assert_eq!(
            Error::Space {
                missing: 1_500_000_000
            }
            .to_string(),
            "the next version needs 1.5 GB more free disk space"
        );
        assert_eq!(
            Error::Space {
                missing: 3_000_000_000
            }
            .to_string(),
            "the next version needs 3 GB more free disk space"
        );
    }
}

//! Which repositories the projects of the listed computers come from, as
//! each computer's daemon tells it (#5592).
//!
//! [`elsewhere_links`] lists projects as one that are certainly clones of one
//! repository. The window keeps one request open to each computer that
//! answers, its own too, and the daemon there answers once something is
//! other than the window knows. A computer that stops answering is asked
//! nothing, and what it told is kept while its rows are listed.
//!
//! An older daemon tells nothing of this and is sent nothing: its projects
//! are listed on their own, or as the person linked them.
//!
//! [`elsewhere_links`]: super::elsewhere_links

use std::{
    collections::{BTreeSet, HashMap},
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use cosmic::iced::futures::Stream;

use crate::{
    control::{ControlClient, ControlError},
    device::{DeviceEndpoint, DeviceId},
    project_catalog::{Checkout, Location},
    project_origins::{HOLD, READING, Reply, Request},
    sidebar::ElsewhereProject,
};

use super::*;
use super::{
    device_activity::{Socket, doesnt_tell},
    workspace_model_sync::{Reconnect, sleep_until_closed},
};

/// Longer than a daemon takes to answer, which reads for a while after it
/// held the request, and may first wait for another window's reading.
const PATIENCE: Duration = HOLD
    .saturating_add(READING)
    .saturating_add(READING)
    .saturating_add(Duration::from_secs(30));

/// The least time between two requests to one computer, whatever its daemon
/// answers.
const PACE: Duration = Duration::from_millis(500);

/// Every project of a computer, by the ID its daemon gave with them.
#[derive(Clone, Debug)]
pub(super) struct Evidence {
    device: DeviceId,
    projects: Arc<[Checkout]>,
    /// The [`Reply::token`] they came with.
    token: String,
}

/// What one computer's daemon said of its projects.
#[derive(Clone, Debug)]
pub(super) struct Arrived {
    asking: uuid::Uuid,
    /// `None` when it doesn't tell, or nothing that can be used.
    told: Option<Evidence>,
}

#[derive(Debug, Default)]
pub(super) struct Origins {
    asking: Vec<(DeviceEndpoint, Asking)>,
    evidence: HashMap<DeviceId, Evidence>,
    /// The projects whose history decides something.
    needed: BTreeSet<Location>,
}

impl Origins {
    /// Asks the computers at `endpoints`, and no others. The one at `own`, this
    /// window's, was never away: when others are listed again, it says only
    /// what changed since it was last asked.
    pub(super) fn ask(&mut self, endpoints: &[DeviceEndpoint], own: DeviceEndpoint) {
        self.asking
            .retain(|(endpoint, _)| endpoints.contains(endpoint));
        for &endpoint in endpoints {
            if !self.asking.iter().any(|(asked, _)| *asked == endpoint) {
                // One that is back tells its histories at once: without them
                // its rows would be listed apart until it is asked again.
                let seen = endpoint
                    .device_id()
                    .filter(|_| endpoint == own)
                    .and_then(|device| self.evidence.get(&device))
                    .map(|evidence| evidence.token.clone());
                let asking = Asking::after(seen);
                asking.want(self.histories(endpoint));
                self.asking.push((endpoint, asking));
            }
        }
    }

    /// The histories needed of the computer at `endpoint`.
    fn histories(&self, endpoint: DeviceEndpoint) -> BTreeSet<PathBuf> {
        let device = endpoint.device_id();
        self.needed
            .iter()
            .filter(|location| device == Some(location.device))
            .map(|location| location.path.clone())
            .collect()
    }

    /// Forgets what computers told that are neither `here` nor listed, and
    /// says whether any had.
    pub(super) fn keep(
        &mut self,
        here: Option<DeviceId>,
        listed: &[Arc<ElsewhereProject>],
    ) -> bool {
        let before = self.evidence.len();
        self.evidence.retain(|device, _| {
            here == Some(*device) || listed.iter().any(|row| row.link == Some(*device))
        });
        self.evidence.len() != before
    }

    /// Takes in what a computer told, and says whether that is other than
    /// before.
    pub(super) fn hear(&mut self, arrived: Arrived) -> bool {
        let Arrived { asking, told } = arrived;
        let Some(device) = self
            .asking
            .iter()
            .find(|(_, asked)| asked.0.id == asking)
            .and_then(|(endpoint, _)| endpoint.device_id())
        else {
            return false;
        };
        match told {
            // Another computer may have answered since the rows were listed.
            Some(told) if told.device == device => {
                let same = self
                    .evidence
                    .get(&device)
                    .is_some_and(|before| before.projects == told.projects);
                self.evidence.insert(device, told);
                !same
            }
            _ => self.evidence.remove(&device).is_some(),
        }
    }

    pub(super) fn evidence(&self) -> Vec<Arc<[Checkout]>> {
        self.evidence
            .values()
            .map(|evidence| Arc::clone(&evidence.projects))
            .collect()
    }

    /// Has the computers also tell the histories of `needed`, and no others.
    pub(super) fn want(&mut self, needed: BTreeSet<Location>) {
        if self.needed == needed {
            return;
        }
        self.needed = needed;
        for (endpoint, asking) in &self.asking {
            asking.want(self.histories(*endpoint));
        }
    }

    pub(super) fn subscriptions(&self) -> Vec<Subscription<Arrived>> {
        self.asking
            .iter()
            .map(|(endpoint, asking)| {
                Subscription::run_with(Source(*endpoint, asking.clone()), stream)
            })
            .collect()
    }

    #[cfg(test)]
    pub(super) fn asked(&self) -> Vec<DeviceEndpoint> {
        self.asking.iter().map(|(endpoint, _)| *endpoint).collect()
    }

    /// What `endpoint`'s daemon is told the window knows already.
    #[cfg(test)]
    pub(super) fn seen(&self, endpoint: DeviceEndpoint) -> Option<&str> {
        let (_, asking) = self.asking.iter().find(|(asked, _)| *asked == endpoint)?;
        asking.0.seen.as_deref()
    }

    /// As if `endpoint`'s daemon had told `checkouts`.
    #[cfg(test)]
    pub(super) fn told(&self, endpoint: DeviceEndpoint, checkouts: Vec<Checkout>) -> Arrived {
        let (_, asking) = self
            .asking
            .iter()
            .find(|(asked, _)| *asked == endpoint)
            .unwrap();
        Arrived {
            asking: asking.0.id,
            told: Some(Evidence {
                device: endpoint.device_id().unwrap(),
                projects: checkouts.into(),
                token: "told".into(),
            }),
        }
    }
}

/// What the window asks one computer, shared with the thread that asks it.
#[derive(Clone, Default)]
struct Asking(Arc<Shared>);

struct Shared {
    id: uuid::Uuid,
    /// The token of what the window knows already, if that still stands.
    seen: Option<String>,
    wanted: Mutex<Wanted>,
    socket: Socket,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            id: uuid::Uuid::new_v4(),
            seen: None,
            wanted: Mutex::default(),
            socket: Socket::default(),
        }
    }
}

#[derive(Default)]
struct Wanted {
    /// The projects whose history the window needs.
    histories: BTreeSet<PathBuf>,
    /// Counts the changes.
    revision: u64,
    /// Whether a request is on its way or held. A connection that is only
    /// being made must not be closed: that would look like a daemon that
    /// doesn't answer.
    waiting: bool,
}

impl std::fmt::Debug for Asking {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_tuple("Asking").field(&self.0.id).finish()
    }
}

impl Asking {
    fn after(seen: Option<String>) -> Self {
        Self(Arc::new(Shared {
            seen,
            ..Shared::default()
        }))
    }

    fn wanted(&self) -> MutexGuard<'_, Wanted> {
        self.0.wanted.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ends the request that is held for less, or for more, so that another
    /// follows it at once.
    fn want(&self, histories: BTreeSet<PathBuf>) {
        let mut wanted = self.wanted();
        if wanted.histories == histories {
            return;
        }
        wanted.histories = histories;
        wanted.revision += 1;
        // Before the thread can read what is wanted now, so that this never
        // ends a request for it.
        if wanted.waiting {
            self.0.socket.release();
        }
    }

    /// What a request made now asks for.
    fn begin(&self) -> (BTreeSet<PathBuf>, u64) {
        let mut wanted = self.wanted();
        wanted.waiting = true;
        (wanted.histories.clone(), wanted.revision)
    }

    /// The request begun at `revision` ended. Whether the window wants
    /// something else since.
    fn end(&self, revision: u64) -> bool {
        let mut wanted = self.wanted();
        wanted.waiting = false;
        wanted.revision != revision
    }
}

/// A connection to a daemon.
trait Daemon {
    /// The ID of its computer.
    fn device(&self) -> Option<DeviceId>;
    /// `Ok(None)` if it is too old to tell, and is asked nothing.
    fn origins(&mut self, request: String) -> Result<Option<String>, ControlError>;
}

impl Daemon for ControlClient {
    fn device(&self) -> Option<DeviceId> {
        self.device_id()
    }

    fn origins(&mut self, request: String) -> Result<Option<String>, ControlError> {
        self.project_origins(request, PATIENCE)
    }
}

/// How asking over one connection ended.
enum Ended {
    /// The window wants something else now.
    Again,
    /// The daemon gave an answer that means nothing here.
    Unusable,
    /// It doesn't tell this, or nobody listens any more.
    Done,
}

/// One computer's requests.
struct Follower<'a> {
    asking: &'a Asking,
    told: &'a async_channel::Sender<Option<Evidence>>,
    /// The token of the last answer, unless the connection was lost since:
    /// then everything is looked at again.
    seen: Option<String>,
    /// How many attempts in a row got no answer.
    failures: u32,
}

/// Asks until nobody listens to `told`, or the daemon turns out to be one that
/// doesn't tell. A computer that comes back with a newer one is asked anew: it
/// was away meanwhile.
fn ask<D: Daemon>(
    asking: &Asking,
    told: &async_channel::Sender<Option<Evidence>>,
    connect: impl Fn() -> Result<D, ControlError>,
) {
    let mut follower = Follower {
        asking,
        told,
        seen: asking.0.seen.clone(),
        failures: 0,
    };
    while !told.is_closed() {
        let ended = connect().and_then(|mut daemon| follower.follow(&mut daemon));
        asking.0.socket.release();
        let tells = match ended {
            Ok(Ended::Again) => continue,
            Ok(Ended::Done) => return,
            Ok(Ended::Unusable) => {
                tracing::debug!("a computer told of its projects in a way that can't be read");
                false
            }
            Err(error) => {
                tracing::debug!(%error, "a computer's projects can't be asked about for now");
                !doesnt_tell(&error)
            }
        };
        if !tells {
            let _ = told.try_send(None);
        }
        follower.seen = None;
        follower.failures = follower.failures.saturating_add(1);
        sleep_until_closed(Reconnect::DEVICE.after(follower.failures), || {
            told.is_closed()
        });
    }
}

impl Follower<'_> {
    fn follow(&mut self, daemon: &mut impl Daemon) -> Result<Ended, ControlError> {
        let Some(device) = daemon.device() else {
            return Ok(Ended::Unusable);
        };
        loop {
            let (histories, revision) = self.asking.begin();
            let request = Request {
                seen: self.seen.clone(),
                histories,
                hold_seconds: HOLD.as_secs(),
            };
            let Ok(request) = request.encode() else {
                return Ok(Ended::Unusable);
            };
            let answer = daemon.origins(request);
            let outdated = self.asking.end(revision);
            let reply = match answer {
                Ok(Some(reply)) => reply,
                Ok(None) => {
                    let _ = self.told.try_send(None);
                    return Ok(Ended::Done);
                }
                Err(_) if outdated => return Ok(Ended::Again),
                Err(error) => return Err(error),
            };
            let Ok(reply) = Reply::decode(&reply) else {
                return Ok(Ended::Unusable);
            };
            self.failures = 0;
            if self.seen.as_ref() != Some(&reply.token) {
                let token = reply.token.clone();
                self.seen = Some(token.clone());
                let evidence = match reply.checkouts(device) {
                    Ok(checkouts) => Some(Evidence {
                        device,
                        projects: checkouts.into(),
                        token,
                    }),
                    Err(reason) => {
                        tracing::debug!(%reason, "a computer's projects are matched with none");
                        None
                    }
                };
                if self.told.try_send(evidence).is_err() {
                    return Ok(Ended::Done);
                }
            }
            std::thread::sleep(PACE);
            if self.told.is_closed() {
                return Ok(Ended::Done);
            }
        }
    }
}

/// One computer's requests, which last as long as their subscription.
struct Source(DeviceEndpoint, Asking);

impl std::hash::Hash for Source {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        "cagents-project-origins".hash(state);
        self.1.0.id.hash(state);
    }
}

/// Ends the requests once dropped: nothing else would wake the thread that
/// waits for an answer.
struct Held(Asking);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.0.socket.stop();
    }
}

fn stream(source: &Source) -> Pin<Box<dyn Stream<Item = Arrived> + Send>> {
    let Source(endpoint, asking) = source;
    let (endpoint, held) = (*endpoint, Held(asking.clone()));
    let (sender, receiver) = async_channel::unbounded();
    let asking = asking.clone();
    let id = asking.0.id;
    let started = std::thread::Builder::new()
        .name("cagents-project-origins".into())
        .spawn(move || {
            ask(&asking, &sender, || {
                let path = endpoint
                    .existing_socket_path()
                    .map_err(ControlError::Connect)?;
                ControlClient::connect_observing_socket(&path, |stream| {
                    asking.0.socket.hold(stream)
                })
            });
        });
    if let Err(error) = started {
        tracing::warn!(%error, ?endpoint, "could not ask a computer about its projects");
    }
    Box::pin(cosmic::iced::futures::stream::unfold(
        (receiver, held),
        move |(receiver, held)| async move {
            let told = receiver.recv().await.ok()?;
            Some((Arrived { asking: id, told }, (receiver, held)))
        },
    ))
}

#[cfg(test)]
mod tests;

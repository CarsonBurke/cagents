//! What the agents on the person's other computers are doing, for a window
//! that shows several (#5592).
//!
//! A device's registry names its projects and channels ([`device_mirrors`])
//! but not whether an agent in one works, waits or finished unread. Its
//! daemon tells that to whoever watches, as it does a phone. The window asks
//! only a daemon already running, reads again only once told something
//! changed, and at most twice a second.
//!
//! [`device_mirrors`]: super::device_mirrors

use std::{
    collections::BTreeMap,
    net::Shutdown,
    os::unix::net::UnixStream,
    pin::Pin,
    sync::{Arc, Mutex},
};

use cosmic::iced::futures::Stream;

use crate::{
    agent::ActivityState,
    agent_execution::directory::Member,
    control::{ControlClient, ControlError},
    device::DeviceEndpoint,
    model::{ChannelId, TerminalId},
    notifications::{Kind, Snapshot, Target},
    sidebar::{AttentionSummary, UpdateConcern},
    terminal::ipc::MobileWatch,
};

use super::workspace_model_sync::{Reconnect, sleep_until_closed};
use super::*;

/// The least time between two reads of one device's sessions or notices, so
/// that many agents working there cost this window a bounded amount.
const READ_INTERVAL: Duration = Duration::from_millis(500);

/// What one session is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Session {
    channel: ChannelId,
    activity: ActivityState,
    limited: bool,
}

type Sessions = BTreeMap<TerminalId, Session>;
/// The sessions with news nobody read, and what is wrong, where something is.
type Unread = BTreeMap<TerminalId, Option<UpdateConcern>>;

/// Why nothing is heard of a device's agents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Loss {
    /// The connection can't be opened, or broke.
    Silent,
    /// Its daemon answered in a version this window can't talk to.
    Incompatible,
}

/// What a device's daemon said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Told {
    Sessions(Sessions),
    Unread(Unread),
    /// Nothing tells this now.
    Lost(Topic, Loss),
}

/// News of one device.
#[derive(Clone, Debug)]
pub struct Arrived {
    pub(super) endpoint: DeviceEndpoint,
    pub(super) told: Told,
}

/// What the window last heard of a device's agents.
#[derive(Debug, Default)]
pub(super) struct Activity {
    sessions: Sessions,
    unread: Unread,
    /// The connections that are down. Each is known by its own news only.
    lost: BTreeMap<Topic, Loss>,
}

/// What a channel's row shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ChannelActivity {
    pub(super) open: bool,
    pub(super) attention: AttentionSummary,
}

impl Activity {
    pub(super) fn hear(&mut self, told: Told) {
        match told {
            Told::Sessions(sessions) => {
                self.lost.remove(&Topic::Sessions);
                self.sessions = sessions;
            }
            Told::Unread(unread) => {
                self.lost.remove(&Topic::Notices);
                self.unread = unread;
            }
            Told::Lost(topic, loss) => {
                self.lost.insert(topic, loss);
            }
        }
    }

    /// Why the device's agents aren't heard of, when they aren't.
    pub(super) fn lost(&self) -> Option<Loss> {
        self.lost.values().copied().max()
    }

    /// What each channel's agents are doing, together.
    pub(super) fn channels(&self) -> BTreeMap<ChannelId, ChannelActivity> {
        let mut channels = BTreeMap::<_, ChannelActivity>::new();
        for (id, session) in &self.sessions {
            let news = self.unread.get(id);
            let channel = channels.entry(session.channel).or_default();
            channel.open = true;
            channel.attention.add(
                AttentionSummary::card(
                    Some(session.activity),
                    news.is_some(),
                    news.copied().flatten(),
                )
                .limited(session.limited),
            );
        }
        channels
    }
}

fn sessions(members: Vec<Member>) -> Sessions {
    members
        .into_iter()
        .filter_map(|member| {
            let session = Session {
                channel: member.session.channel?,
                // An agent that exited waits for nothing, whatever it said
                // last.
                activity: if member.exited {
                    ActivityState::Idle
                } else {
                    member.session.state
                },
                limited: member.limit.is_some(),
            };
            Some((member.session.id, session))
        })
        .collect()
}

fn unread(snapshot: &Snapshot) -> Unread {
    let mut unread = Unread::new();
    for notice in &snapshot.notices {
        if notice.acknowledged {
            continue;
        }
        let session = match notice.event.target {
            Target::Session(session) => session,
            _ => match notice.event.source_session() {
                Some(session) => session,
                None => continue,
            },
        };
        let concern = match notice.event.evidence.kind {
            Kind::Failed => Some(UpdateConcern::Failed),
            Kind::Interrupted => Some(UpdateConcern::Unconfirmed),
            _ => None,
        };
        let kept = unread.entry(session).or_default();
        *kept = (*kept).max(concern);
    }
    unread
}

/// What one connection watches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Topic {
    Sessions,
    Notices,
}

impl Topic {
    fn watch(self) -> MobileWatch {
        match self {
            Self::Sessions => MobileWatch::Sessions,
            Self::Notices => MobileWatch::Notifications,
        }
    }

    fn read(self, client: &mut ControlClient) -> Result<Told, ControlError> {
        Ok(match self {
            Self::Sessions => {
                let members = match client.mobile_sessions_with_requests()? {
                    Some(members) => members,
                    None => client.mobile_sessions()?,
                };
                Told::Sessions(sessions(members))
            }
            Self::Notices => Told::Unread(unread(&client.read_notifications()?)),
        })
    }

    /// What is known of a daemon that answers but doesn't tell this.
    fn untold(self) -> Told {
        match self {
            Self::Sessions => Told::Sessions(Sessions::new()),
            Self::Notices => Told::Unread(Unread::new()),
        }
    }
}

/// The connection a watch waits on, which the window closes when it stops
/// watching: nothing else would wake it.
#[derive(Clone, Default)]
pub(super) struct Socket(Arc<Mutex<Connection>>);

#[derive(Default)]
enum Connection {
    #[default]
    Connecting,
    Connected(UnixStream),
    /// The window stopped watching, so none opened since is kept.
    Stopped,
}

impl Socket {
    pub(super) fn hold(&self, stream: &UnixStream) -> std::io::Result<()> {
        let mut connection = self.0.lock().unwrap();
        if matches!(*connection, Connection::Stopped) {
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        *connection = Connection::Connected(stream.try_clone()?);
        Ok(())
    }

    /// Closes the connection of a watch that ended, so the daemon doesn't
    /// keep it through the wait before the next.
    pub(super) fn release(&self) {
        self.close(|connection| match connection {
            Connection::Stopped => Connection::Stopped,
            _ => Connection::Connecting,
        });
    }

    pub(super) fn stop(&self) {
        self.close(|_| Connection::Stopped);
    }

    fn close(&self, next: impl FnOnce(&Connection) -> Connection) {
        let mut connection = self.0.lock().unwrap();
        let next = next(&connection);
        if let Connection::Connected(stream) = std::mem::replace(&mut *connection, next) {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

/// Closes its connections once dropped.
#[derive(Default)]
struct Watching([Socket; 2]);

impl Drop for Watching {
    fn drop(&mut self) {
        self.0.iter().for_each(Socket::stop);
    }
}

/// Whether the daemon answered, and only doesn't tell what was asked, as an
/// older one. It isn't lost. One too busy now is asked again like a lost one.
pub(super) fn doesnt_tell(error: &ControlError) -> bool {
    matches!(
        error,
        ControlError::Remote {
            retryable: false,
            ..
        } | ControlError::ConnectionRejected {
            retryable: false,
            ..
        } | ControlError::UnexpectedResponse { .. }
    )
}

/// Watches `topic` until nobody listens to `told`.
fn watch(
    topic: Topic,
    told: &async_channel::Sender<Told>,
    socket: &Socket,
    connect: impl Fn() -> Result<ControlClient, ControlError>,
) {
    let mut failures: u32 = 0;
    while !told.is_closed() {
        let ended =
            connect().and_then(|mut client| follow(topic, &mut client, told, &mut failures));
        socket.release();
        if let Err(error) = ended {
            tracing::debug!(%error, ?topic, "a device's agents can't be watched for now");
            let _ = told.try_send(match error {
                ControlError::UnsupportedVersion { .. } => Told::Lost(topic, Loss::Incompatible),
                error if doesnt_tell(&error) => topic.untold(),
                _ => Told::Lost(topic, Loss::Silent),
            });
        }
        failures = failures.saturating_add(1);
        sleep_until_closed(Reconnect::DEVICE.after(failures), || told.is_closed());
    }
}

/// Watches first, then reads, so a change that races the read is still
/// announced.
fn follow(
    topic: Topic,
    client: &mut ControlClient,
    told: &async_channel::Sender<Told>,
    failures: &mut u32,
) -> Result<(), ControlError> {
    client.watch_mobile(topic.watch())?;
    let mut last = topic.read(client)?;
    // It told something, so its next silence is a new one.
    *failures = 0;
    if told.try_send(last.clone()).is_err() {
        return Ok(());
    }
    loop {
        client.next_mobile_change()?;
        if told.is_closed() {
            return Ok(());
        }
        std::thread::sleep(READ_INTERVAL);
        let now = topic.read(client)?;
        if now != last {
            last = now.clone();
            if told.try_send(now).is_err() {
                return Ok(());
            }
        }
    }
}

/// One device's watch, which lives as long as its subscription.
struct Source(DeviceEndpoint);

impl std::hash::Hash for Source {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        "cagents-device-activity".hash(state);
        self.0.hash(state);
    }
}

fn stream(source: &Source) -> Pin<Box<dyn Stream<Item = Arrived> + Send>> {
    let endpoint = source.0;
    let (sender, receiver) = async_channel::unbounded();
    let watching = Watching::default();
    for (topic, socket) in [Topic::Sessions, Topic::Notices]
        .into_iter()
        .zip(watching.0.iter().cloned())
    {
        let told = sender.clone();
        let started = std::thread::Builder::new()
            .name("cagents-device-activity".into())
            .spawn(move || {
                watch(topic, &told, &socket, || {
                    let path = endpoint
                        .existing_socket_path()
                        .map_err(ControlError::Connect)?;
                    ControlClient::connect_observing_socket(&path, |stream| socket.hold(stream))
                });
            });
        if let Err(error) = started {
            tracing::warn!(%error, ?endpoint, "could not watch another device's agents");
        }
    }
    // The watch ends with this stream, which holds its connections.
    Box::pin(cosmic::iced::futures::stream::unfold(
        (receiver, watching),
        move |(receiver, watching)| async move {
            let told = receiver.recv().await.ok()?;
            Some((Arrived { endpoint, told }, (receiver, watching)))
        },
    ))
}

/// Watches the agents on `endpoint`'s device.
pub(super) fn subscription(endpoint: DeviceEndpoint) -> Subscription<Message> {
    Subscription::run_with(Source(endpoint), stream).map(Message::DeviceActivityArrived)
}

#[cfg(test)]
mod tests;

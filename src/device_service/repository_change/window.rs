//! The window's side: asks the selected device for a change, and has the
//! device stop it when the person cancels.

use super::{Reply, Request};
use crate::{
    agent_execution::Authority,
    control::{ControlClient, ControlError, DEVICE_OPERATION_DEADLINE},
    device_service::{self, Operation},
    process::CancellationToken,
    terminal_ipc::{ProtocolErrorCode, capabilities::Capability, named::RepositoryChange},
};
use std::{
    net::Shutdown,
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

/// How long the device has to end a cancelled change and say what became of
/// it. A pull may take ten seconds to finish joining the branches and more to
/// undo that.
const ANSWER_WITHIN: Duration = Duration::from_secs(45);

/// How long one attempt to cancel waits for the device.
const CANCEL_WITHIN: Duration = Duration::from_secs(10);

/// Between attempts that didn't reach the device.
const RETRY: Duration = Duration::from_secs(2);

/// Whether the selected device can stop a change, as it said when it was last
/// asked for one. A window works with one device for as long as it is open.
static STOPS_CHANGES: AtomicBool = AtomicBool::new(false);

/// Whether cancelling reaches the selected device. A change learns it as it
/// connects, so one that has just begun may yet find that it does: the device
/// hadn't been asked before, or was updated since.
pub fn device_stops_changes() -> bool {
    STOPS_CHANGES.load(Ordering::Relaxed)
}

/// Why [`change`] has no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// Nothing came of it: it was never sent, or the device or its Git
    /// refused it.
    Failed(String),
    /// It was sent, and the device never said what became of it. It may be
    /// done, or still running.
    Unknown(String),
}

type Connect = Arc<dyn Fn() -> Result<ControlClient, String> + Send + Sync>;

/// Has the selected device carry out `request`, a stoppable
/// [`RepositoryRequest`](crate::repository::RepositoryRequest) as JSON, and
/// returns its reply as JSON. Cancelling has the device stop it, and this
/// still waits for what became of it. A device that predates cancelling runs
/// it to its end.
pub fn change(request: String, cancel: &CancellationToken) -> Result<String, Failure> {
    change_through(
        request,
        cancel,
        connect,
        Arc::new(|| {
            device_service::connect_to_cancel(
                Authority::from_environment(),
                crate::control::daemon_autostart_disabled(),
                selected_socket,
                device_service::ready_client,
                device_service::reader_message,
            )
        }),
    )
}

/// Has the selected device carry out `request`, a
/// [`RepositoryRequest`](crate::repository::RepositoryRequest) as JSON that
/// nothing may stop half way, and returns its reply as JSON.
///
/// This gives up after two minutes. A device that is up to date hasn't begun
/// it by then, or is done with it; an older one may make the change yet.
pub fn change_whole(request: String) -> Result<String, Failure> {
    whole_through(&mut connect().map_err(Failure::Failed)?, request)
}

fn whole_through(client: &mut ControlClient, request: String) -> Result<String, Failure> {
    match client.device_operation(Operation::Repository(request)) {
        Ok(device_service::Reply::Repository(reply)) => Ok(reply),
        Ok(_) => Err(unreadable()),
        Err(error) => Err(failure(error)),
    }
}

/// A connection of its own for each change. The device counts how long a
/// change has been waited for from when it last answered on that connection.
fn connect() -> Result<ControlClient, String> {
    device_service::connect_described(
        Authority::from_environment(),
        crate::control::daemon_autostart_disabled(),
        selected_socket,
        device_service::ready_client,
        device_service::reader_message,
    )
}

fn selected_socket() -> Result<PathBuf, String> {
    crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string())
}

/// Asks over the connection `connect` makes, and cancels over those of
/// `connect_to_cancel`.
fn change_through(
    request: String,
    cancel: &CancellationToken,
    connect: impl FnOnce() -> Result<ControlClient, String>,
    connect_to_cancel: Connect,
) -> Result<String, Failure> {
    let unless_cancelled = || {
        if cancel.is_cancelled() {
            Err(Failure::Failed("It was cancelled before it began.".into()))
        } else {
            Ok(())
        }
    };
    unless_cancelled()?;
    let mut client = connect().map_err(Failure::Failed)?;
    let stops = client.supports(Capability::RepositoryChange);
    STOPS_CHANGES.store(stops, Ordering::Relaxed);
    unless_cancelled()?;
    if !stops {
        return whole_through(&mut client, request);
    }
    let operation = Uuid::new_v4();
    let run = Request::Run { operation, request }
        .encode()
        .map_err(Failure::Failed)?;
    let connection = client
        .connection()
        .map_err(|error| Failure::Failed(error.to_string()))?;
    let stopper = Stopper::watch(operation, cancel, connection, connect_to_cancel)
        .map_err(|error| Failure::Failed(format!("Couldn't start a thread: {error}")))?;
    let answer = client
        .request_named_until(
            RepositoryChange(run),
            Instant::now() + DEVICE_OPERATION_DEADLINE,
        )
        .map_err(failure)
        .and_then(|reply| match reply.as_deref().map(Reply::decode) {
            Some(Ok(Reply::Answered(reply))) => Ok(reply),
            _ => Err(unreadable()),
        });
    if !matches!(answer, Err(Failure::Unknown(_))) {
        stopper.nothing_left_to_stop();
    }
    answer
}

fn unreadable() -> Failure {
    Failure::Unknown("The device's answer could not be read.".into())
}

/// Only a daemon that refuses a request says that nothing came of it. One that
/// reports an internal error, or nothing, may have done all of it or be at it
/// still.
fn failure(error: ControlError) -> Failure {
    match &error {
        ControlError::Remote {
            code: ProtocolErrorCode::Internal,
            ..
        } => return Failure::Unknown(device_service::reader_message(error)),
        ControlError::Remote { .. } | ControlError::NotSent(_) | ControlError::DeviceAccess(_) => {
            return Failure::Failed(device_service::reader_message(error));
        }
        _ => {}
    }
    tracing::warn!(%error, "a change on the device was never answered");
    let device = crate::device::selected().map_or("The device", |device| device.name.as_str());
    Failure::Unknown(format!(
        "{device} stopped answering before it said what became of it."
    ))
}

/// Has the device stop a change that is cancelled before this is dropped.
struct Stopper {
    /// Nobody waits for the change's answer any more.
    settled: Arc<AtomicBool>,
    /// The device has said that the change is over.
    over: Arc<AtomicBool>,
    wake: SyncSender<()>,
}

impl Stopper {
    /// Watches from threads of its own, which outlive this for as long as a
    /// stalled link holds them: the report must not wait for that.
    fn watch(
        operation: Uuid,
        cancel: &CancellationToken,
        connection: UnixStream,
        connect: Connect,
    ) -> std::io::Result<Self> {
        let (wake, woken) = mpsc::sync_channel(1);
        let settled = Arc::new(AtomicBool::new(false));
        let over = Arc::new(AtomicBool::new(false));
        let stopper = Self {
            settled: Arc::clone(&settled),
            over: Arc::clone(&over),
            wake: wake.clone(),
        };
        let cancel = cancel.clone();
        thread::Builder::new()
            .name("device-git-cancel".into())
            .spawn(move || {
                let _cancelled = cancel.register_signal(wake);
                while !cancel.is_cancelled() {
                    if settled.load(Ordering::Acquire) {
                        return;
                    }
                    let _ = woken.recv();
                }
                let deadline = Instant::now() + ANSWER_WITHIN;
                if let Err(error) = thread::Builder::new()
                    .name("device-git-stop".into())
                    .spawn(move || stop(operation, &connect, &over, deadline))
                {
                    tracing::warn!(%error, "could not ask the device to stop a change");
                }
                while !settled.load(Ordering::Acquire) {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        // Ends the wait for an answer that isn't coming.
                        let _ = connection.shutdown(Shutdown::Both);
                        return;
                    }
                    let _ = woken.recv_timeout(left);
                }
            })?;
        Ok(stopper)
    }

    fn nothing_left_to_stop(&self) {
        self.over.store(true, Ordering::Release);
    }
}

impl Drop for Stopper {
    fn drop(&mut self) {
        self.settled.store(true, Ordering::Release);
        // A full channel already holds a wake.
        let _ = self.wake.try_send(());
    }
}

/// Asks the device to stop `operation` until it hears of it. Once is enough:
/// the device also remembers a cancel that overtook its change. Losing the
/// change's own connection doesn't end this, as the device goes on with it.
fn stop(operation: Uuid, connect: &Connect, over: &AtomicBool, deadline: Instant) {
    while !over.load(Ordering::Acquire) && Instant::now() < deadline {
        match ask_to_stop(operation, connect) {
            Ok(()) => return,
            Err(error) => tracing::debug!(%error, "could not ask the device to stop a change"),
        }
        thread::sleep(RETRY);
    }
}

fn ask_to_stop(operation: Uuid, connect: &Connect) -> Result<(), String> {
    let request = Request::Cancel { operation }.encode()?;
    // No answer from a daemon that lacks this: the one that ran the change,
    // and the change with it, are gone.
    connect()?
        .request_named_until(RepositoryChange(request), Instant::now() + CANCEL_WITHIN)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests;

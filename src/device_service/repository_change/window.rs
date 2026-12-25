//! The window's side: asks the selected device for a change, and has the
//! device stop it when the person cancels.

use super::{Reply, Request};
use crate::{
    control::{ControlClient, ControlError, DEVICE_OPERATION_DEADLINE},
    device_service::{self, Operation},
    process::CancellationToken,
    terminal_ipc::{ProtocolErrorCode, capabilities::Capability, named::RepositoryChange},
};
use std::{
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::{
        Arc, Mutex, PoisonError,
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
static STOPS_CHANGES: Mutex<Option<bool>> = Mutex::new(None);

/// Whether cancelling reaches the selected device: `None` until it has
/// answered this window's first change.
pub fn device_stops_changes() -> Option<bool> {
    *STOPS_CHANGES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Why [`change`] has no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The device wasn't asked, refused, or was asked and not cancelled.
    Failed(String),
    /// It was cancelled and the device never said what became of it.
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
        Arc::new(|| {
            device_service::connect_described(
                crate::agent_execution::Authority::from_environment(),
                crate::control::daemon_autostart_disabled(),
                || crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string()),
                device_service::ready_client,
                device_service::reader_message,
            )
        }),
    )
}

fn change_through(
    request: String,
    cancel: &CancellationToken,
    connect: Connect,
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
    *STOPS_CHANGES.lock().unwrap_or_else(PoisonError::into_inner) = Some(stops);
    unless_cancelled()?;
    if !stops {
        return match client.device_operation(Operation::Repository(request)) {
            Ok(device_service::Reply::Repository(reply)) => Ok(reply),
            Ok(_) => Err(Failure::Failed("Unexpected device response".into())),
            Err(error) => Err(failure(error, cancel)),
        };
    }
    let operation = Uuid::new_v4();
    let run = Request::Run { operation, request }
        .encode()
        .map_err(Failure::Failed)?;
    let connection = client
        .connection()
        .map_err(|error| Failure::Failed(error.to_string()))?;
    let _stopper = Stopper::watch(operation, cancel, connection, connect)
        .map_err(|error| Failure::Failed(format!("Couldn't start a thread: {error}")))?;
    let reply = client
        .request_named_until(
            RepositoryChange(run),
            Instant::now() + DEVICE_OPERATION_DEADLINE,
        )
        .map_err(|error| failure(error, cancel))?;
    match reply.as_deref().map(Reply::decode) {
        Some(Ok(Reply::Answered(reply))) => Ok(reply),
        _ => Err(unreadable(cancel)),
    }
}

fn unreadable(cancel: &CancellationToken) -> Failure {
    let message = "The device's answer could not be read.".to_owned();
    if cancel.is_cancelled() {
        Failure::Unknown(message)
    } else {
        Failure::Failed(message)
    }
}

/// Only a daemon that refuses a request says that nothing came of it. One that
/// reports an internal error, or nothing, may have done all of it.
fn failure(error: ControlError, cancel: &CancellationToken) -> Failure {
    let refused = match &error {
        ControlError::Remote { code, .. } => *code != ProtocolErrorCode::Internal,
        ControlError::NotSent(_) | ControlError::DeviceAccess(_) => true,
        _ => false,
    };
    if refused || !cancel.is_cancelled() {
        return Failure::Failed(device_service::reader_message(error));
    }
    tracing::warn!(%error, "a cancelled change on the device was never answered");
    let device = crate::device::selected().map_or("The device", |device| device.name.as_str());
    Failure::Unknown(format!(
        "{device} stopped answering before it said what became of it."
    ))
}

/// Has the device stop `operation` once it is cancelled, until dropped.
struct Stopper {
    settled: Arc<AtomicBool>,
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
        let stopper = Self {
            settled: Arc::clone(&settled),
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
                let asking = {
                    let settled = Arc::clone(&settled);
                    move || stop(operation, &connect, &settled, deadline)
                };
                if let Err(error) = thread::Builder::new()
                    .name("device-git-stop".into())
                    .spawn(asking)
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
}

impl Drop for Stopper {
    fn drop(&mut self) {
        self.settled.store(true, Ordering::Release);
        // A full channel already holds a wake.
        let _ = self.wake.try_send(());
    }
}

/// Asks the device to stop `operation` until it hears of it. Once is enough:
/// the device also remembers a cancel that overtook its change.
fn stop(operation: Uuid, connect: &Connect, settled: &AtomicBool, deadline: Instant) {
    while !settled.load(Ordering::Acquire) && Instant::now() < deadline {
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

//! The window's side: asks the selected device for a change, and has the
//! device stop it when the person cancels.

use super::{REVIEW_FETCH_WITHIN, Reply, Request};
use crate::{
    agent_execution::Authority,
    control::{ControlClient, ControlError, DEVICE_OPERATION_DEADLINE},
    device_service::{self, Operation, Steps, steps::connect},
    process::CancellationToken,
    repository::{ExistingPrCheckoutPlan, VerifiedPrCheckout},
    terminal_ipc::{
        FrameError, ProtocolErrorCode,
        capabilities::Capability,
        named::{RepositoryChange, WorktreeCreation},
    },
    worktree_creation,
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

/// How long one attempt to cancel waits for the device.
const CANCEL_WITHIN: Duration = Duration::from_secs(10);

/// Between attempts that didn't reach the device.
const RETRY: Duration = Duration::from_secs(2);

/// How long a change may take for the next to go on its connection. The device
/// counts the next one's time from when this one reached it: the earliest that
/// its window can have asked.
const QUICK: Duration = Duration::from_secs(2);

/// Whether the selected device can stop a change, as it said when a window last
/// connected to it for one or for a step of a checkout. A window works with one
/// device for as long as it is open.
static STOPS_CHANGES: AtomicBool = AtomicBool::new(false);

/// Whether cancelling reaches the selected device. A change learns it as it
/// connects, so one that has just begun may yet find that it does: the device
/// hadn't been asked before, or was updated since.
pub fn device_stops_changes() -> bool {
    STOPS_CHANGES.load(Ordering::Relaxed)
}

/// Learns from a connection to the selected device whether it can stop a
/// change, and says so.
pub(in crate::device_service) fn learn(client: &ControlClient) -> bool {
    let stops = client.supports(Capability::RepositoryChange);
    STOPS_CHANGES.store(stops, Ordering::Relaxed);
    stops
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

/// A change as it is asked of the device.
trait Change {
    type Answer;

    /// How long the device has for all of it.
    const WITHIN: Duration;

    /// How long the device has to end it once it is cancelled, and to say what
    /// became of it.
    const ENDS_WITHIN: Duration;

    fn request(self, operation: Uuid) -> Request;

    fn answer(reply: Reply) -> Option<Self::Answer>;

    /// Asks a device that can't stop it, which runs it to its end.
    fn ask_older(self, client: &mut ControlClient) -> Result<Self::Answer, Failure>;
}

/// A stoppable [`RepositoryRequest`](crate::repository::RepositoryRequest) as
/// JSON.
struct Command(String);

impl Change for Command {
    type Answer = String;
    const WITHIN: Duration = DEVICE_OPERATION_DEADLINE;
    /// A pull may take ten seconds to finish joining the branches and more to
    /// undo that.
    const ENDS_WITHIN: Duration = Duration::from_secs(45);

    fn request(self, operation: Uuid) -> Request {
        Request::Run {
            operation,
            request: self.0,
        }
    }

    fn answer(reply: Reply) -> Option<String> {
        match reply {
            Reply::Answered(reply) => Some(reply),
            _ => None,
        }
    }

    fn ask_older(self, client: &mut ControlClient) -> Result<String, Failure> {
        whole_through(client, self.0)
    }
}

/// Fetching a pull request for its review, as JSON like [`Command`]'s.
struct ReviewFetch(Command);

impl Change for ReviewFetch {
    type Answer = String;
    const WITHIN: Duration = REVIEW_FETCH_WITHIN;
    const ENDS_WITHIN: Duration = Command::ENDS_WITHIN;

    fn request(self, operation: Uuid) -> Request {
        self.0.request(operation)
    }

    fn answer(reply: Reply) -> Option<String> {
        Command::answer(reply)
    }

    fn ask_older(self, client: &mut ControlClient) -> Result<String, Failure> {
        self.0.ask_older(client)
    }
}

/// Checking a pull request out into a worktree that exists.
struct Checkout(ExistingPrCheckoutPlan);

impl Change for Checkout {
    type Answer = VerifiedPrCheckout;
    /// Fetches from the forge.
    const WITHIN: Duration = Duration::from_secs(10 * 60);
    /// One that has begun to change the checkout finishes first, for which Git
    /// has two minutes.
    const ENDS_WITHIN: Duration = Duration::from_secs(150);

    fn request(self, operation: Uuid) -> Request {
        Request::CheckOut {
            operation,
            plan: Box::new(self.0),
        }
    }

    fn answer(reply: Reply) -> Option<VerifiedPrCheckout> {
        match reply {
            Reply::CheckedOut(receipt) => Some(*receipt),
            _ => None,
        }
    }

    fn ask_older(self, client: &mut ControlClient) -> Result<VerifiedPrCheckout, Failure> {
        let request = worktree_creation::Request::ReconcilePullRequest(Box::new(self.0))
            .encode()
            .map_err(Failure::Failed)?;
        let reply = client
            .request_named_until(WorktreeCreation(request), Instant::now() + Self::WITHIN)
            .map_err(failure)?
            .ok_or_else(|| {
                Failure::Failed(device_service::device_outdated(
                    crate::device::selected().map(|device| device.name.as_str()),
                    worktree_creation::CANNOT_CHECK_OUT,
                ))
            })?;
        match worktree_creation::Reply::decode(&reply) {
            Ok(worktree_creation::Reply::Reconciled(receipt)) => Ok(*receipt),
            _ => Err(unreadable()),
        }
    }
}

type Connect = Arc<dyn Fn() -> Result<ControlClient, String> + Send + Sync>;

/// Has the selected device carry out `request`, a stoppable
/// [`RepositoryRequest`](crate::repository::RepositoryRequest) as JSON, and
/// returns its reply as JSON. Cancelling has the device stop it, and this
/// still waits for what became of it. A device that predates cancelling runs
/// it to its end.
pub fn change(
    request: String,
    cancel: &CancellationToken,
    steps: &mut Steps,
) -> Result<String, Failure> {
    change_on_device(Command(request), cancel, steps)
}

/// As [`change`], for a request that
/// [fetches for a review](crate::repository::RepositoryRequest::fetches_for_review)
/// and may take longer.
pub fn fetch_for_review(request: String, cancel: &CancellationToken) -> Result<String, Failure> {
    change_on_device(ReviewFetch(Command(request)), cancel, &mut Steps::default())
}

/// Has the selected device check a pull request out as `plan` was confirmed.
/// Cancelling is as for [`change`], except that a checkout that has begun to
/// change the worktree finishes.
pub fn check_out(
    plan: &ExistingPrCheckoutPlan,
    cancel: &CancellationToken,
) -> Result<VerifiedPrCheckout, Failure> {
    change_on_device(Checkout(plan.clone()), cancel, &mut Steps::default())
}

fn change_on_device<C: Change>(
    change: C,
    cancel: &CancellationToken,
    steps: &mut Steps,
) -> Result<C::Answer, Failure> {
    change_through(
        change,
        cancel,
        steps,
        || connect(device_service::reader_message),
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
pub fn change_whole(request: String, steps: &mut Steps) -> Result<String, Failure> {
    let mut client = steps
        .take(|| connect(device_service::reader_message))
        .map_err(Failure::Failed)?;
    let reply = whole_through(&mut client, request)?;
    steps.keep(client);
    Ok(reply)
}

fn whole_through(client: &mut ControlClient, request: String) -> Result<String, Failure> {
    match client.or_not_sent(|client| client.device_operation(Operation::Repository(request))) {
        Ok(device_service::Reply::Repository(reply)) => Ok(reply),
        Ok(_) => Err(unreadable()),
        Err(error) => Err(failure(error)),
    }
}

fn selected_socket() -> Result<PathBuf, String> {
    crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string())
}

/// Asks over the connection of `steps`, or the one `connect` makes, and cancels
/// over those of `connect_to_cancel`.
fn change_through<C: Change>(
    change: C,
    cancel: &CancellationToken,
    steps: &mut Steps,
    connect: impl FnOnce() -> Result<ControlClient, String>,
    connect_to_cancel: Connect,
) -> Result<C::Answer, Failure> {
    let unless_cancelled = || {
        if cancel.is_cancelled() {
            Err(Failure::Failed("It was cancelled before it began.".into()))
        } else {
            Ok(())
        }
    };
    unless_cancelled()?;
    let mut client = steps.take(connect).map_err(Failure::Failed)?;
    let stops = learn(&client);
    unless_cancelled()?;
    if !stops {
        let answer = change.ask_older(&mut client)?;
        steps.keep(client);
        return Ok(answer);
    }
    let operation = Uuid::new_v4();
    let request = change
        .request(operation)
        .encode()
        .map_err(Failure::Failed)?;
    let connection = client
        .connection()
        .map_err(|error| Failure::Failed(error.to_string()))?;
    let stopper = Stopper::watch(
        operation,
        cancel,
        connection,
        connect_to_cancel,
        C::ENDS_WITHIN,
    )
    .map_err(|error| Failure::Failed(format!("Couldn't start a thread: {error}")))?;
    let asked = Instant::now();
    let answer = client
        .or_not_sent(|client| {
            client.request_named_until(RepositoryChange(request), asked + C::WITHIN)
        })
        .map_err(failure)
        .and_then(|reply| {
            reply
                .and_then(|reply| Reply::decode(&reply).ok())
                .and_then(C::answer)
                .ok_or_else(unreadable)
        });
    if !matches!(answer, Err(Failure::Unknown(_))) {
        stopper.nothing_left_to_stop();
    }
    // Once cancelled, the stopper may yet close it.
    if answer.is_ok() && !cancel.is_cancelled() && asked.elapsed() < QUICK {
        steps.keep(client);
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
    let device = crate::device::selected().map_or("The device", |device| device.name.as_str());
    match &error {
        ControlError::NotSent(cause)
            if matches!(**cause, ControlError::Frame(FrameError::Io(_))) =>
        {
            tracing::warn!(%error, "a change never reached the device");
            return Failure::Failed(format!(
                "This change couldn't be sent to {device}, so it wasn't made. Try again."
            ));
        }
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
    /// stalled link holds them: the report must not wait for that. Once it is
    /// cancelled, the change's answer has `ends_within` to come.
    fn watch(
        operation: Uuid,
        cancel: &CancellationToken,
        connection: UnixStream,
        connect: Connect,
        ends_within: Duration,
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
                let deadline = Instant::now() + ends_within;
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

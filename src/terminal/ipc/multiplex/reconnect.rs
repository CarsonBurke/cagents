//! Private proof of reconnect ownership for an already-admitted daemon mux.
//!
//! The connector owns endpoint identity, authentication and stream admission.
//! The supervisor keeps the initial, trusted daemon proof and a shared receive
//! budget. It never sends an application request or reopens a logical stream
//! from a previous epoch. The owner receives newly admitted lanes and decides
//! which operations to issue on them.
//! A fixed lane admission is all-or-none when old chunks hold receive grants.
//! The fixture reconnects with a control-only lane set agreed by both peers
//! before they switch to mux. A registered lane starts with a full send
//! window, so delaying local registration while the peer can send can discard
//! data or interrupt the whole connection. Adding bulk on the same socket needs
//! an acknowledged lane open that reserves capacity at each end before data,
//! allocates fresh IDs within the epoch, and is cancelled on disconnect.

use std::{collections::BTreeMap, future::Future, io, time::Duration};

use thiserror::Error;
use tokio::{
    net::UnixStream,
    sync::{mpsc, watch},
    time::{sleep, timeout},
};

use crate::{model::HostSessionProof, terminal::ipc::FrameError};

use super::{
    FlowError, ReceiveBudget, StreamId, Traffic,
    driver::{Driver, DriverError, Lane},
};

/// This value comes from a trusted admission boundary. Matching a proof does
/// not authenticate a raw socket or qualify it to switch to mux framing.
struct Admitted {
    socket: UnixStream,
    proof: HostSessionProof,
    streams: Vec<(StreamId, Traffic)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Starting,
    Ready(u64),
    Reconnecting(u64),
    Rejected,
}

struct Binding {
    epoch: u64,
    lanes: BTreeMap<StreamId, Lane>,
}

enum DialFailure {
    /// A transport attempt ended before reaching admission. A new socket may
    /// try again with the original proof.
    Unavailable,
    /// Admission failed definitively. A different proof needs a fresh owner.
    Rejected,
}

#[derive(Debug, Error)]
enum Error {
    #[error("a reconnect owner requires the complete proof of an admitted daemon")]
    IncompleteProof,
    #[error("the daemon rejected the pinned reconnect")]
    Rejected,
    #[error("the multiplex epoch counter is exhausted")]
    EpochExhausted,
    #[error(transparent)]
    Flow(#[from] FlowError),
    #[error(transparent)]
    Driver(#[from] DriverError),
}

async fn no_owner(status: &watch::Sender<Status>, bindings: &mpsc::Sender<Binding>) {
    tokio::select! {
        _ = status.closed() => {}
        _ = bindings.closed() => {}
    }
}

/// One future dials for all waiters. Dropping the last observer or the binding
/// owner drops the attempt. Connectors must consequently own their sockets
/// inside the dial future, without a detached blocking handshake.
/// The binding owner drains its queue independently of status, because watch
/// receivers can skip intermediate Ready states.
async fn run<Attempt: Future<Output = Result<Admitted, DialFailure>>>(
    initial: Admitted,
    attempt_timeout: Duration,
    retry_delay: Duration,
    mut dial: impl FnMut(HostSessionProof) -> Attempt,
    bindings: mpsc::Sender<Binding>,
    status: watch::Sender<Status>,
) -> Result<(), Error> {
    if !initial.proof.is_complete() {
        return Err(Error::IncompleteProof);
    }
    let pin = initial.proof.clone();
    let budget = ReceiveBudget::default();
    let mut epoch: u64 = 0;
    let mut admitted = initial;
    loop {
        // Hold at most one admitted replacement while the owner takes the
        // last binding. The old driver has already relinquished its lanes.
        let permit = tokio::select! {
            biased;
            () = no_owner(&status, &bindings) => return Ok(()),
            permit = bindings.reserve() => match permit {
                Ok(permit) => permit,
                Err(_) => return Ok(()),
            },
        };
        let (driver, lanes) = Driver::new(admitted.socket, budget.clone(), admitted.streams)?;
        permit.send(Binding { epoch, lanes });
        if status.send(Status::Ready(epoch)).is_err() {
            return Ok(());
        }

        let outcome = tokio::select! {
            biased;
            () = no_owner(&status, &bindings) => return Ok(()),
            outcome = driver.run() => outcome,
        };
        match outcome {
            Ok(()) => return Ok(()),
            Err(error) if connection_ended(&error) => {}
            Err(error) => return Err(error.into()),
        }

        if status.send(Status::Reconnecting(epoch)).is_err() {
            return Ok(());
        }
        admitted = loop {
            let attempt = tokio::select! {
                biased;
                () = no_owner(&status, &bindings) => return Ok(()),
                attempt = async { timeout(attempt_timeout, dial(pin.clone())).await } => attempt,
            };
            match attempt {
                Ok(Ok(admitted)) if admitted.proof == pin => break admitted,
                Ok(Ok(_)) | Ok(Err(DialFailure::Rejected)) => {
                    let _ = status.send(Status::Rejected);
                    return Err(Error::Rejected);
                }
                Ok(Err(DialFailure::Unavailable)) | Err(_) => {}
            }
            tokio::select! {
                biased;
                () = no_owner(&status, &bindings) => return Ok(()),
                () = sleep(retry_delay) => {}
            }
        };
        epoch = epoch.checked_add(1).ok_or(Error::EpochExhausted)?;
    }
}

fn connection_ended(error: &DriverError) -> bool {
    match error {
        DriverError::Disconnected => true,
        DriverError::Io(error) | DriverError::Frame(FrameError::Io(error)) => matches!(
            error.kind(),
            io::ErrorKind::BrokenPipe
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::NotConnected
                | io::ErrorKind::UnexpectedEof
        ),
        _ => false,
    }
}

mod tests;

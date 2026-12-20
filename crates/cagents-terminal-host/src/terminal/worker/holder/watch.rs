//! Observe only the authenticated original control socket and process pins.
//! Descriptor handover remains synchronous; this parser handles report frames.
use super::*;
use tokio::io::unix::AsyncFd;

pub(super) struct Watch {
    task: tokio::task::JoinHandle<()>,
    done: Receiver<()>,
}

impl Watch {
    pub(super) fn start(
        control: UnixStream,
        root: &PinnedProcess,
        holder: &PinnedProcess,
        released: std::io::PipeReader,
        exits: Sender<ChildExit>,
        acknowledge: Sender<Result<Acknowledgement, String>>,
        pinned_family: Arc<std::sync::Mutex<Vec<super::super::close_processes::PinnedMember>>>,
        reported: bool,
    ) -> Result<Self, String> {
        let runtime = crate::terminal::reactor::runtime()?;
        // Register every owned descriptor before admitting the observer.
        let _entered = runtime.enter();
        let control = AsyncFd::new(control).map_err(|error| error.to_string())?;
        let observe_exit = |process: &PinnedProcess| {
            AsyncFd::with_interest(
                process.exit_readiness().try_clone_to_owned()?,
                tokio::io::Interest::READABLE,
            )
        };
        let root = observe_exit(root).map_err(|error| format!("watch terminal root: {error}"))?;
        let holder =
            observe_exit(holder).map_err(|error| format!("watch terminal holder: {error}"))?;
        let released = AsyncFd::new(released).map_err(|error| error.to_string())?;
        let (finished, done) = crossbeam_channel::bounded::<()>(0);
        let task = runtime.spawn(async move {
            let _finished = finished;
            observe(
                control,
                root,
                holder,
                released,
                exits,
                acknowledge,
                pinned_family,
                reported,
            )
            .await;
        });
        Ok(Self { task, done })
    }

    /// The owner closes its release pipe before calling this. Metadata I/O
    /// cannot make Holder::drop wait indefinitely, even on a partial frame.
    pub(super) fn stop(self) {
        if matches!(
            self.done.recv_timeout(RELEASE_GRACE),
            Err(crossbeam_channel::RecvTimeoutError::Timeout)
        ) {
            self.task.abort();
            tracing::warn!("terminal holder observer exceeded its cancellation deadline");
        }
    }
}

async fn observe(
    control: AsyncFd<UnixStream>,
    root: AsyncFd<OwnedFd>,
    holder: AsyncFd<OwnedFd>,
    released: AsyncFd<std::io::PipeReader>,
    exits: Sender<ChildExit>,
    acknowledge: Sender<Result<Acknowledgement, String>>,
    pinned_family: Arc<std::sync::Mutex<Vec<super::super::close_processes::PinnedMember>>>,
    mut reported: bool,
) {
    loop {
        let response = tokio::select! {
            biased;
            _ = released.readable() => return,
            response = receive_report(&control) => response,
        };
        match response {
            Ok(Some(Report::Exited {
                wait_status,
                survivors,
            })) if !reported => {
                reported = true;
                if !survivors.is_empty() {
                    record_pinned_into(&pinned_family, pin_exited_survivors(&survivors));
                }
                let _ = exits.try_send(Ok(Some(exit_status(wait_status))));
            }
            Ok(Some(Report::Detached)) => {
                let _ = acknowledge.try_send(Ok(Acknowledgement::Detached));
                return;
            }
            Ok(Some(Report::ScreenCached)) => {
                let _ = acknowledge.try_send(Ok(Acknowledgement::ScreenCached));
            }
            Ok(Some(Report::AdoptionCommitted)) => {
                let _ = acknowledge.try_send(Ok(Acknowledgement::AdoptionCommitted));
            }
            Ok(Some(Report::Failed(message))) => {
                let _ = acknowledge.try_send(Err(message));
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
        // A continuously ready holder must not monopolize other streams.
        tokio::task::yield_now().await;
    }
    if reported {
        return;
    }
    tracing::warn!("terminal holder control closed without a root exit report");
    // A socket failure alone cannot establish either process's exit. The
    // original holder may still be serving a parked terminal.
    tokio::select! {
        biased;
        _ = released.readable() => {},
        result = async { tokio::try_join!(root.readable(), holder.readable()) } => {
            if result.is_ok() {
                let _ = exits.try_send(Ok(None));
            }
        },
    }
}

async fn receive_report(control: &AsyncFd<UnixStream>) -> io::Result<Option<Report>> {
    let mut header = [0u8; 4];
    if !receive_exact(control, &mut header, true).await? {
        return Ok(None);
    }
    let length = u32::from_le_bytes(header);
    if length > MAX_FRAME {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut body = vec![0u8; length as usize];
    receive_exact(control, &mut body, false).await?;
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

async fn receive_exact(
    control: &AsyncFd<UnixStream>,
    bytes: &mut [u8],
    allow_eof: bool,
) -> io::Result<bool> {
    let mut filled = 0;
    while filled < bytes.len() {
        let mut ready = control.readable().await?;
        let result = ready.try_io(|fd| {
            // MSG_DONTWAIT is per call: changing O_NONBLOCK here would also
            // change the owner's cloned socket and its bounded control writes.
            // SAFETY: owned socket and remaining writable slice span the call.
            let count = unsafe {
                libc::recv(
                    fd.get_ref().as_raw_fd(),
                    bytes[filled..].as_mut_ptr().cast(),
                    (bytes.len() - filled).min(64 * 1024),
                    libc::MSG_DONTWAIT,
                )
            };
            if count < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(count as usize)
            }
        });
        match result {
            Err(_) => continue,
            Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => continue,
            Ok(Err(error)) => return Err(error),
            Ok(Ok(0)) if filled == 0 && allow_eof => return Ok(false),
            Ok(Ok(0)) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(Ok(count)) => filled += count,
        }
        if filled < bytes.len() {
            tokio::task::yield_now().await;
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests;

//! Stopping the work of a request whose client no longer waits for it.

use super::request_abandoned;
use crate::process::CancellationToken;
use std::os::{fd::AsRawFd, unix::net::UnixStream};

/// Runs `work` with a token that is cancelled once the client on `stream`
/// hangs up. The kernel reports the hang-up, so nothing is polled for it; the
/// waiting thread lives as long as `work`.
pub(super) fn while_connected<T>(
    stream: &UnixStream,
    work: impl FnOnce(&CancellationToken) -> T,
) -> T {
    let token = CancellationToken::new();
    let Ok((working, finished)) = UnixStream::pair() else {
        return work(&token);
    };
    std::thread::scope(|scope| {
        let watched = std::thread::Builder::new()
            .name("cagents-request-hangup".into())
            .spawn_scoped(scope, || watch(stream, finished, &token));
        if let Err(error) = watched {
            tracing::warn!(%error, "a request can't be stopped by its client hanging up");
        }
        // Dropped as `work` returns or panics, which ends the watch.
        let _working = working;
        work(&token)
    })
}

fn watch(stream: &UnixStream, finished: UnixStream, token: &CancellationToken) {
    #[cfg(target_os = "linux")]
    let hang_up = libc::POLLRDHUP;
    #[cfg(not(target_os = "linux"))]
    let hang_up = libc::POLLIN;
    let mut sockets = [
        libc::pollfd {
            fd: stream.as_raw_fd(),
            events: hang_up,
            revents: 0,
        },
        libc::pollfd {
            fd: finished.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    // SAFETY: both descriptors outlive the call, which writes only `revents`.
    while unsafe { libc::poll(sockets.as_mut_ptr(), sockets.len() as libc::nfds_t, -1) } < 0 {
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return;
        }
    }
    // Elsewhere than on Linux a request sent ahead also wakes this; it then
    // stops watching, and `work` runs to its end.
    if sockets[1].revents == 0 && request_abandoned(stream, true) {
        token.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn hanging_up_cancels_the_work_and_finishing_ends_the_watch() {
        let (client, daemon) = UnixStream::pair().unwrap();
        // The work ends though the client stays connected.
        assert!(!while_connected(&daemon, CancellationToken::is_cancelled));

        let stopped = while_connected(&daemon, |token| {
            let (wake, woken) = mpsc::sync_channel(1);
            let _waker = token.register_signal(wake);
            client.shutdown(std::net::Shutdown::Both).unwrap();
            woken
                .recv_timeout(std::time::Duration::from_secs(10))
                .is_ok()
                && token.is_cancelled()
        });
        assert!(stopped);
    }
}

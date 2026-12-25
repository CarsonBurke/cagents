//! Bridges process shutdown signals to the native event loop.

use std::hash::{Hash, Hasher};
use std::io;
use std::time::Duration;

use cosmic::iced::Subscription;
use tokio::signal::unix::{Signal, SignalKind, signal};

// The window close, language server reap and chat handoffs are bounded. Leave
// time for the session writer and renderer teardown before forcing termination.
pub(crate) const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub struct TerminationRequests(async_channel::Receiver<()>);

impl Hash for TerminationRequests {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // The process has one watcher for the lifetime of its window.
        "cagents-ui-termination".hash(state);
    }
}

impl TerminationRequests {
    pub fn install() -> io::Result<Self> {
        watch(SHUTDOWN_TIMEOUT).map(Self)
    }

    pub fn subscription(&self) -> Subscription<()> {
        Subscription::run_with(self.clone(), |requests| requests.0.clone())
    }
}

fn watch(timeout: Duration) -> io::Result<async_channel::Receiver<()>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?;
    let (requests, receiver) = async_channel::bounded(1);
    let (ready, installed) = std::sync::mpsc::sync_channel(0);

    // Tokio installs process-wide handlers. Keep listening on a dedicated
    // thread even if iced gets stuck or tears its runtime down before the
    // process finishes saving.
    std::thread::Builder::new()
        .name("cagents-ui-termination".into())
        .spawn(move || {
            runtime.block_on(async move {
                let mut terminate = install(SignalKind::terminate());
                let mut hangup = install(SignalKind::hangup());
                let _ = ready.send(());
                if terminate.is_none() && hangup.is_none() {
                    return;
                }

                let first = next_signal(&mut terminate, &mut hangup).await;
                let _ = requests.try_send(());
                let last = tokio::time::timeout(timeout, next_signal(&mut terminate, &mut hangup))
                    .await
                    .unwrap_or(first);
                end_by_signal(last);
            });
        })?;
    installed.recv().map_err(io::Error::other)?;
    Ok(receiver)
}

fn install(kind: SignalKind) -> Option<Signal> {
    match disposition(kind.as_raw_value()).and_then(|current| {
        // A launcher such as nohup can deliberately ignore this signal.
        if current == libc::SIG_IGN {
            Ok(None)
        } else {
            signal(kind).map(Some)
        }
    }) {
        Ok(signal) => signal,
        Err(error) => {
            tracing::warn!(%error, ?kind, "could not install UI shutdown signal handler");
            None
        }
    }
}

fn disposition(signal: libc::c_int) -> io::Result<libc::sighandler_t> {
    let mut action = std::mem::MaybeUninit::<libc::sigaction>::uninit();
    // SAFETY: the null action leaves the disposition unchanged and a
    // successful call initializes the result at the supplied pointer.
    unsafe {
        if libc::sigaction(signal, std::ptr::null(), action.as_mut_ptr()) == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(action.assume_init().sa_sigaction)
    }
}

async fn next_signal(terminate: &mut Option<Signal>, hangup: &mut Option<Signal>) -> libc::c_int {
    tokio::select! {
        () = receive(terminate) => libc::SIGTERM,
        () = receive(hangup) => libc::SIGHUP,
    }
}

async fn receive(signal: &mut Option<Signal>) {
    if let Some(signal) = signal
        && signal.recv().await.is_some()
    {
        return;
    }
    std::future::pending().await
}

fn end_by_signal(signal: libc::c_int) -> ! {
    // SAFETY: these signals terminate the process by default. The calls take
    // scalar arguments and bypass cleanup that may already be wedged.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
        libc::_exit(128 + signal);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::process::{Child, ChildStdout, Command};

    const CASE: &str = "CAGENTS_UI_TERMINATION_TEST_CASE";
    const READY: &str = "shutdown signal watcher ready";
    const DELIVERED: &str = "shutdown signal delivered";
    const CHILD_TIMEOUT: Duration = Duration::from_secs(10);

    // Signals are process-wide. Use a fresh process for each case, with no
    // iced event loop. The watchdog must still work after the receiver drops.
    #[tokio::test]
    async fn a_signal_requests_shutdown_and_a_stuck_process_can_still_end() {
        if let Ok(case) = std::env::var(CASE) {
            let deadline = match case.as_str() {
                "timeout" | "ignored" => Duration::from_millis(500),
                "repeat" => SHUTDOWN_TIMEOUT,
                _ => panic!("unknown termination test case"),
            };
            if case == "ignored" {
                assert_eq!(disposition(libc::SIGHUP).unwrap(), libc::SIG_IGN);
            }
            let receiver = watch(deadline).unwrap();
            if case == "ignored" {
                assert_eq!(disposition(libc::SIGHUP).unwrap(), libc::SIG_IGN);
            }
            println!("{READY}");
            receiver.recv().await.unwrap();
            drop(receiver);
            println!("{DELIVERED}");
            std::future::pending::<()>().await;
            return;
        }

        for (case, first, second) in [
            ("timeout", libc::SIGHUP, None),
            ("repeat", libc::SIGTERM, Some(libc::SIGHUP)),
            ("ignored", libc::SIGTERM, None),
        ] {
            let mut command = Command::new(std::env::current_exe().unwrap());
            let hangup = if case == "ignored" {
                libc::SIG_IGN
            } else {
                libc::SIG_DFL
            };
            // SAFETY: the child sets its initial dispositions using only
            // async-signal-safe calls before exec.
            unsafe {
                command.pre_exec(move || {
                    for (signal, handler) in
                        [(libc::SIGTERM, libc::SIG_DFL), (libc::SIGHUP, hangup)]
                    {
                        if libc::signal(signal, handler) == libc::SIG_ERR {
                            return Err(io::Error::last_os_error());
                        }
                    }
                    Ok(())
                });
            }
            let mut child = command
                .args([
                    "--exact",
                    "termination::tests::a_signal_requests_shutdown_and_a_stuck_process_can_still_end",
                    "--nocapture",
                ])
                .env(CASE, case)
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
            wait_for(&mut lines, READY).await;
            send(&child, first);
            wait_for(&mut lines, DELIVERED).await;
            if let Some(second) = second {
                send(&child, second);
            }
            let status = tokio::time::timeout(CHILD_TIMEOUT, child.wait())
                .await
                .expect("the watchdog ended the test process")
                .unwrap();
            assert_eq!(status.signal(), Some(second.unwrap_or(first)), "{case}");
        }
    }

    async fn wait_for(lines: &mut tokio::io::Lines<BufReader<ChildStdout>>, marker: &str) {
        tokio::time::timeout(CHILD_TIMEOUT, async {
            while let Some(line) = lines.next_line().await.unwrap() {
                if line == marker {
                    return;
                }
            }
            panic!("test process exited before announcing {marker}");
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {marker}"));
    }

    fn send(child: &Child, signal: libc::c_int) {
        let pid = libc::pid_t::try_from(child.id().unwrap()).unwrap();
        // SAFETY: the child still belongs to this handle and has not been reaped.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
    }
}

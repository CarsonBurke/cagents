use crate::model::agent_recovery::reports::{
    MAX_REPORT_BYTES, REPORTER_ENV, Report, SOCKET_ENV, TOKEN_ENV,
};
use crossbeam_channel::Sender;
use portable_pty::CommandBuilder;
use std::{
    fs, io,
    os::unix::{fs::PermissionsExt, net::UnixDatagram},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{io::unix::AsyncFd, task::JoinHandle};
use uuid::Uuid;

const MAX_PROCESSES: usize = 16;
const RECEIVE_BATCH: usize = 32;

pub(super) struct Reports {
    path: PathBuf,
    inbox: Arc<Inbox>,
    receive: JoinHandle<()>,
}

struct Inbox {
    socket: AsyncFd<UnixDatagram>,
    token: Uuid,
    reports: Mutex<Vec<Report>>,
    pending: AtomicBool,
}

impl Reports {
    pub(super) fn bind(command: &mut CommandBuilder, wake: Sender<()>) -> io::Result<Self> {
        let directory = crate::daemon::RuntimePaths::discover()
            .map_err(io::Error::other)?
            .directory;
        Self::bind_in(&directory, command, wake)
    }

    fn bind_in(
        directory: &Path,
        command: &mut CommandBuilder,
        wake: Sender<()>,
    ) -> io::Result<Self> {
        let executable = crate::process::current_executable()?;
        crate::secure_file::reject_symlink_components(directory)?;
        crate::secure_file::validate_owned_directory(directory)?;
        if fs::metadata(directory)?.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::other(
                "terminal report socket directory is not private",
            ));
        }
        let runtime = super::super::reactor::runtime().map_err(io::Error::other)?;
        let name = Uuid::new_v4();
        let path = directory.join(format!("report-{}", name.simple()));
        let socket =
            crate::descriptor::with_socket_address(&path, |path| UnixDatagram::bind(path))?;
        let result = (|| {
            let _entered = runtime.enter();
            socket.set_nonblocking(true)?;
            Ok::<_, io::Error>(Arc::new(Inbox {
                socket: AsyncFd::new(socket)?,
                token: Uuid::new_v4(),
                reports: Mutex::new(Vec::new()),
                pending: AtomicBool::new(false),
            }))
        })();
        let inbox = match result {
            Ok(inbox) => inbox,
            Err(error) => {
                let _ = fs::remove_file(&path);
                return Err(error);
            }
        };
        let receive = runtime.spawn({
            let inbox = Arc::clone(&inbox);
            async move {
                while let Ok(mut ready) = inbox.socket.readable().await {
                    if matches!(ready.try_io(|_| inbox.receive(&wake)), Ok(Err(_))) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            }
        });
        command.env(REPORTER_ENV, executable);
        command.env(SOCKET_ENV, &path);
        command.env(TOKEN_ENV, inbox.token.to_string());
        Ok(Self {
            path,
            inbox,
            receive,
        })
    }

    pub(super) fn pending(&self) -> bool {
        self.inbox.pending.load(Ordering::Acquire)
    }

    pub(super) fn latest(&self) -> Vec<Report> {
        let mut reports = self.inbox.reports.lock().unwrap_or_else(|p| p.into_inner());
        // Drain in forced observations too. A synchronous hook can have sent
        // its report before the reactor gets to the socket wake.
        let _ = self.inbox.drain(&mut reports);
        self.inbox.pending.store(false, Ordering::Release);
        reports.clone()
    }
}

impl Drop for Reports {
    fn drop(&mut self) {
        self.receive.abort();
        let _ = fs::remove_file(&self.path);
    }
}

impl Inbox {
    fn receive(&self, wake: &Sender<()>) -> io::Result<()> {
        let mut reports = self.reports.lock().unwrap_or_else(|p| p.into_inner());
        let result = self.drain(&mut reports);
        if result
            .as_ref()
            .is_err_and(|error| error.kind() != io::ErrorKind::WouldBlock)
        {
            reports.clear();
            self.pending.store(true, Ordering::Release);
        }
        if self.pending.load(Ordering::Acquire) {
            let _ = wake.try_send(());
        }
        result
    }

    fn drain(&self, reports: &mut Vec<Report>) -> io::Result<()> {
        let mut bytes = [0; MAX_REPORT_BYTES + 1];
        for _ in 0..RECEIVE_BATCH {
            let size = match self.socket.get_ref().recv(&mut bytes) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if size > MAX_REPORT_BYTES {
                continue;
            }
            let Some(report) = Report::decode(&bytes[..size], self.token) else {
                continue;
            };
            if let Some(index) = reports
                .iter()
                .position(|old| old.process() == report.process())
            {
                if !report.supersedes(&reports[index]) {
                    continue;
                }
                reports.remove(index);
            } else if reports.len() == MAX_PROCESSES {
                reports.remove(0);
            }
            reports.push(report);
            self.pending.store(true, Ordering::Release);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Provider;
    use std::time::Duration;

    #[test]
    fn terminal_socket_wakes_for_authenticated_lifecycle_reports() {
        let temp = tempfile::tempdir().unwrap();
        crate::secure_file::prepare_private_directory(temp.path()).unwrap();
        let (wake, woken) = crossbeam_channel::bounded(1);
        let mut command = CommandBuilder::new("/bin/sh");
        let reports = Reports::bind_in(temp.path(), &mut command, wake).unwrap();
        let path = reports.path.clone();
        let token = command.get_env(TOKEN_ENV).unwrap().to_str().unwrap();
        let socket = UnixDatagram::unbound().unwrap();
        let send = |token: &str, pid: i32| {
            let report = serde_json::json!({
                "token": token,
                "pid": pid,
                "start": 456,
                "provider": Provider::Claude,
                "account": temp.path().join("claude"),
                "sent_at": std::time::SystemTime::now(),
                "hook": {
                    "hook_event_name": "SessionStart",
                    "source": "clear",
                    "session_id": "a1b2c3d4-2222-4111-8111-123456789abc"
                }
            });
            let bytes = serde_json::to_vec(&report).unwrap();
            crate::descriptor::with_socket_address(&path, |address| {
                socket.send_to(&bytes, address)
            })
            .unwrap();
        };
        send(&Uuid::new_v4().to_string(), 123);
        send(token, 124);
        woken.recv_timeout(Duration::from_secs(3)).unwrap();
        let latest = reports.latest();
        assert_eq!(latest.len(), 1);
        assert_eq!(latest[0].process().pid, 124);
        drop(reports);
        assert!(!path.exists());
    }
}

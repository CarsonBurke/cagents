use super::CommandBuilder;
use crate::model::agent_recovery::reports::{MAX_REPORT_BYTES, Report, SOCKET_ENV, TOKEN_ENV};
use crossbeam_channel::Sender;
use serde::{Deserialize, Serialize};
use std::{
    fmt, fs, io,
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::{
            fs::{FileTypeExt, MetadataExt},
            net::UnixDatagram,
        },
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{io::unix::AsyncFd, runtime::Runtime, task::JoinHandle};
use uuid::Uuid;

const MAX_PROCESSES: usize = 16;
const RECEIVE_BATCH: usize = 32;

fn is_report_socket_name(name: &std::ffi::OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let Some(hex) = name.strip_prefix("report-") else {
        return false;
    };
    hex.len() == 32 && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Removes orphaned `report-<32-hex-uuid>` Unix datagram sockets in `directory`
/// whose holder died without unlinking them. Live sockets are probed with a
/// zero-byte `connect` and left untouched without waking their receivers.
pub fn sweep_stale_in(directory: &Path) -> io::Result<usize> {
    match fs::symlink_metadata(directory) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    }
    crate::secure_file::reject_symlink_components(directory)?;
    crate::secure_file::validate_owned_directory(directory)?;
    if fs::metadata(directory)?.mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "terminal report socket directory is not private",
        ));
    }
    let mut removed = 0;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if !is_report_socket_name(&entry.file_name()) {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.file_type().is_socket() {
            continue;
        }
        let (device, inode) = (metadata.dev(), metadata.ino());
        let probe = UnixDatagram::unbound()?;
        let refused = match crate::descriptor::with_socket_address(&path, move |address| {
            probe.connect(address)
        }) {
            Ok(()) => false,
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => true,
            Err(_) => false,
        };
        if !refused {
            continue;
        }
        if fs::symlink_metadata(&path).is_ok_and(|current| {
            current.file_type().is_socket() && current.dev() == device && current.ino() == inode
        }) && fs::remove_file(&path).is_ok()
        {
            removed += 1;
        }
    }
    Ok(removed)
}

/// The holder keeps the address and the bound socket until the terminal ends.
pub(super) struct Endpoint {
    path: PathBuf,
    device: u64,
    inode: u64,
    socket: UnixDatagram,
    token: Token,
    retire_on_drop: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct PublishedEndpoint {
    path: PathBuf,
    device: u64,
    inode: u64,
    token: Token,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(transparent)]
pub(super) struct Token(Uuid);

impl fmt::Debug for Token {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<conversation report token>")
    }
}

impl Endpoint {
    pub(super) fn bind_in(directory: &Path, command: &mut CommandBuilder) -> io::Result<Self> {
        crate::secure_file::reject_symlink_components(directory)?;
        crate::secure_file::validate_owned_directory(directory)?;
        if fs::metadata(directory)?.mode() & 0o077 != 0 {
            return Err(io::Error::other(
                "terminal report socket directory is not private",
            ));
        }
        let name = Uuid::new_v4();
        let path = directory.join(format!("report-{}", name.simple()));
        let socket =
            crate::descriptor::with_socket_address(&path, |path| UnixDatagram::bind(path))?;
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => {
                let _ = fs::remove_file(&path);
                return Err(error);
            }
        };
        let endpoint = Self {
            path,
            device: metadata.dev(),
            inode: metadata.ino(),
            socket,
            token: Token(Uuid::new_v4()),
            retire_on_drop: true,
        };
        endpoint.socket.set_nonblocking(true)?;
        command.env(SOCKET_ENV, &endpoint.path);
        command.env(TOKEN_ENV, endpoint.token.0.to_string());
        Ok(endpoint)
    }

    pub(super) fn publication(&self) -> (PublishedEndpoint, BorrowedFd<'_>) {
        (
            PublishedEndpoint {
                path: self.path.clone(),
                device: self.device,
                inode: self.inode,
                token: self.token,
            },
            self.socket.as_fd(),
        )
    }

    pub(super) fn from_published(
        published: PublishedEndpoint,
        socket: OwnedFd,
    ) -> io::Result<Self> {
        let socket = UnixDatagram::from(socket);
        socket.set_nonblocking(true)?;
        Ok(Self {
            path: published.path,
            device: published.device,
            inode: published.inode,
            socket,
            token: published.token,
            retire_on_drop: true,
        })
    }

    pub(super) fn disarm_retirement(&mut self) {
        self.retire_on_drop = false;
    }

    fn retire(&self) {
        if fs::symlink_metadata(&self.path)
            .is_ok_and(|metadata| metadata.dev() == self.device && metadata.ino() == self.inode)
        {
            let _ = fs::remove_file(&self.path);
        }
    }

    pub(super) fn offer(&self) -> (Token, BorrowedFd<'_>) {
        (self.token, self.socket.as_fd())
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        if self.retire_on_drop {
            self.retire();
        }
    }
}

pub(super) struct Reports {
    inbox: Arc<Inbox>,
    wake: Sender<()>,
    runtime: &'static Runtime,
    receive: Option<JoinHandle<()>>,
}

struct Inbox {
    socket: AsyncFd<UnixDatagram>,
    token: Token,
    state: Mutex<Received>,
    pending: AtomicBool,
}

#[derive(Default)]
struct Received {
    active: bool,
    reports: Vec<Report>,
}

impl Reports {
    pub(super) fn new(token: Token, socket: OwnedFd, wake: Sender<()>) -> io::Result<Self> {
        let runtime = super::super::reactor::runtime().map_err(io::Error::other)?;
        let _entered = runtime.enter();
        Ok(Self {
            inbox: Arc::new(Inbox {
                socket: AsyncFd::new(UnixDatagram::from(socket))?,
                token,
                state: Mutex::default(),
                pending: AtomicBool::new(false),
            }),
            wake,
            runtime,
            receive: None,
        })
    }

    pub(super) fn resume(&mut self) {
        if self.receive.is_some() {
            return;
        }
        self.inbox
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .active = true;
        self.receive = Some(self.runtime.spawn({
            let inbox = Arc::clone(&self.inbox);
            let wake = self.wake.clone();
            async move {
                while let Ok(mut ready) = inbox.socket.readable().await {
                    if matches!(ready.try_io(|_| inbox.receive(&wake)), Ok(Err(_))) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            }
        }));
    }

    pub(super) fn suspend(&mut self) {
        if let Some(receive) = self.receive.take() {
            // The same lock covers every recv. A cancelled task can already
            // be inside try_io when abort is called.
            self.inbox
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .active = false;
            receive.abort();
        }
    }

    pub(super) fn pending(&self) -> bool {
        self.inbox.pending.load(Ordering::Acquire)
    }

    pub(super) fn latest(&self) -> Vec<Report> {
        let mut state = self.inbox.state.lock().unwrap_or_else(|p| p.into_inner());
        // Drain in forced observations too. A synchronous hook can have sent
        // its report before the reactor gets to the socket wake.
        if state.active {
            let _ = self.inbox.drain(&mut state.reports);
        }
        self.inbox.pending.store(false, Ordering::Release);
        state.reports.clone()
    }
}

impl Drop for Reports {
    fn drop(&mut self) {
        self.suspend();
    }
}

impl Inbox {
    fn receive(&self, wake: &Sender<()>) -> io::Result<()> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if !state.active {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let result = self.drain(&mut state.reports);
        if result
            .as_ref()
            .is_err_and(|error| error.kind() != io::ErrorKind::WouldBlock)
        {
            state.reports.clear();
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
            let Some(report) = Report::decode(&bytes[..size], self.token.0) else {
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
    use std::time::{Duration, Instant};

    #[test]
    fn terminal_socket_wakes_for_authenticated_lifecycle_reports() {
        let temp = tempfile::tempdir().unwrap();
        crate::secure_file::prepare_private_directory(temp.path()).unwrap();
        let (wake, woken) = crossbeam_channel::bounded(1);
        let mut command = CommandBuilder::new("/bin/sh");
        let endpoint = Endpoint::bind_in(temp.path(), &mut command).unwrap();
        let (token, descriptor) = endpoint.offer();
        let mut reports =
            Reports::new(token, descriptor.try_clone_to_owned().unwrap(), wake).unwrap();
        reports.resume();
        let path = endpoint.path.clone();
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
        assert!(path.exists());
        drop(endpoint);
        assert!(!path.exists());
    }

    #[test]
    fn disarmed_endpoint_transfers_retirement_without_removing_replaced_paths() {
        let temp = tempfile::tempdir().unwrap();
        crate::secure_file::prepare_private_directory(temp.path()).unwrap();
        let mut command = CommandBuilder::new("/bin/sh");
        let mut daemon_endpoint = Endpoint::bind_in(temp.path(), &mut command).unwrap();
        let path = daemon_endpoint.path.clone();
        let (published, fd) = daemon_endpoint.publication();
        let holder_endpoint =
            Endpoint::from_published(published, fd.try_clone_to_owned().unwrap()).unwrap();

        // After startup grant, dropping the daemon's copy keeps the socket for
        // the holder, which retires it when the terminal ends.
        daemon_endpoint.disarm_retirement();
        drop(daemon_endpoint);
        assert!(path.exists());
        drop(holder_endpoint);
        assert!(!path.exists());

        // Dropping a retiring endpoint never removes a different inode placed at
        // the same path.
        let mut command = CommandBuilder::new("/bin/sh");
        let endpoint = Endpoint::bind_in(temp.path(), &mut command).unwrap();
        let path = endpoint.path.clone();
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"replacement").unwrap();
        drop(endpoint);
        assert_eq!(fs::read(&path).unwrap(), b"replacement");
    }

    /// Sweeps the one dead socket in `directory`. A process that another test
    /// is just starting holds a copy of every open socket until its program
    /// runs, so the socket can live a moment longer than its holder.
    fn sweep_one(directory: &Path) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match sweep_stale_in(directory).unwrap() {
                0 => assert!(Instant::now() < deadline, "the dead socket stays"),
                swept => return assert_eq!(swept, 1),
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn sweep_removes_only_dead_report_sockets_without_waking_live_receivers() {
        let temp = tempfile::tempdir().unwrap();
        crate::secure_file::prepare_private_directory(temp.path()).unwrap();

        // Live report socket attached to an active Reports task.
        let (wake, woken) = crossbeam_channel::bounded(1);
        let mut live_command = CommandBuilder::new("/bin/sh");
        let live_endpoint = Endpoint::bind_in(temp.path(), &mut live_command).unwrap();
        let live_path = live_endpoint.path.clone();
        let (token, descriptor) = live_endpoint.offer();
        let mut reports =
            Reports::new(token, descriptor.try_clone_to_owned().unwrap(), wake).unwrap();
        reports.resume();

        // Dead report socket: bound, disarmed, then dropped without unlinking.
        let mut dead_command = CommandBuilder::new("/bin/sh");
        let mut dead_endpoint = Endpoint::bind_in(temp.path(), &mut dead_command).unwrap();
        let dead_path = dead_endpoint.path.clone();
        dead_endpoint.disarm_retirement();
        drop(dead_endpoint);
        assert!(dead_path.exists());

        // Non-socket file with matching name, symlink with matching name, and
        // unrelated socket must all be ignored.
        let regular_path = temp
            .path()
            .join(format!("report-{}", Uuid::new_v4().simple()));
        fs::write(&regular_path, b"not a socket").unwrap();
        let symlink_path = temp
            .path()
            .join(format!("report-{}", Uuid::new_v4().simple()));
        std::os::unix::fs::symlink(&regular_path, &symlink_path).unwrap();
        let unrelated_socket_path = temp.path().join("other-socket");
        let unrelated_socket = UnixDatagram::bind(&unrelated_socket_path).unwrap();
        drop(unrelated_socket);
        let short_name_socket_path = temp.path().join("report-short");
        let short_socket = UnixDatagram::bind(&short_name_socket_path).unwrap();
        drop(short_socket);

        sweep_one(temp.path());
        assert!(!dead_path.exists(), "dead report socket must be swept");
        assert!(live_path.exists(), "live report socket must remain");
        assert!(regular_path.exists(), "regular file must remain");
        assert!(
            fs::symlink_metadata(&symlink_path).is_ok(),
            "symlink must remain"
        );
        assert!(
            unrelated_socket_path.exists(),
            "unrelated socket must remain"
        );
        assert!(
            short_name_socket_path.exists(),
            "non-uuid report socket must remain"
        );
        assert!(
            woken.recv_timeout(Duration::from_millis(100)).is_err(),
            "probing a live report socket must not wake Reports"
        );
        assert!(!reports.pending());

        drop(reports);
        drop(live_endpoint);
    }

    #[test]
    fn sweep_handles_report_socket_paths_longer_than_sun_path() {
        let temp = tempfile::tempdir().unwrap();
        crate::secure_file::prepare_private_directory(temp.path()).unwrap();
        let mut deep = temp.path().to_path_buf();
        for segment in 0..4 {
            deep.push(format!("long-directory-segment-{segment:02}-padding"));
            fs::create_dir(&deep).unwrap();
            crate::secure_file::prepare_private_directory(&deep).unwrap();
        }
        assert!(
            deep.as_os_str().len() > 110,
            "directory path should exceed sun_path limit"
        );
        let mut command = CommandBuilder::new("/bin/sh");
        let mut dead_endpoint = Endpoint::bind_in(&deep, &mut command).unwrap();
        let dead_path = dead_endpoint.path.clone();
        dead_endpoint.disarm_retirement();
        drop(dead_endpoint);
        assert!(dead_path.exists());

        sweep_one(&deep);
        assert!(!dead_path.exists());
    }
}

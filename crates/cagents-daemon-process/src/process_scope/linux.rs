//! The systemd backend: a transient scope from the OS user manager, divided
//! into cgroup v2 leaves that systemd-oomd chooses between.
use std::{
    fs,
    io::{self, Read},
    os::{
        fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
        unix::{ffi::OsStrExt, net::UnixStream, process::CommandExt},
    },
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

mod manager;
mod workload;
pub use workload::ProviderScope;

const TIMEOUT: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(10);
const EARLY_MEMBERSHIP_POLL: Duration = Duration::from_millis(2);
const EARLY_MEMBERSHIP_WINDOW: Duration = Duration::from_millis(30);
const INVISIBLE_MANAGER: &str = "user manager peer is not visible and owned";
// The Host test runner enables test-support in its matched cagentsd helper.
const ENROLLMENT_TEST_EVIDENCE: bool = cfg!(any(test, feature = "test-support"));

fn cgroup(pid: u32) -> io::Result<String> {
    Procfs::open()?.cgroup(pid)
}

fn manager_runtime() -> std::path::PathBuf {
    // The OS user manager is independent of cagents' isolated application/test
    // runtime namespace and the provider's account environment.
    cagents::user_runtime::user_manager_runtime()
}

fn manager_socket() -> std::path::PathBuf {
    manager_runtime().join("systemd/private")
}

pub(crate) fn manager_available() -> bool {
    manager_socket().exists()
}

/// Positive kernel proof about the fixed OS user manager, not its bus broker.
///
/// Numeric PIDs in StartTransientUnit belong to the manager's PID namespace.
/// A visible peer PID alone does not suffice: a descendant namespace's manager
/// is visible too, but would interpret the same number differently. The peer
/// pidfd binds its lifetime without reopening a reusable numeric PID, and its
/// procfs fdinfo names the namespaces it occupies. The fdinfo needs no ptrace
/// access, unlike PIDFD_GET_PID_NAMESPACE or /proc/PID/ns, which the OS user
/// manager denies us because it holds CAP_WAKE_ALARM. Missing kernel support or
/// denied proof deliberately leaves launch unchanged.
struct ManagerNamespace {
    _connection: UnixStream,
    peer: OwnedFd,
    procfs: Procfs,
}

impl ManagerNamespace {
    fn connect() -> io::Result<Self> {
        Self::connect_at(&manager_socket())
    }

    fn connect_at(path: &Path) -> io::Result<Self> {
        cagents::secure_file::reject_symlink_components(path)?;
        Self::from_connection(connect_nonblocking(path)?, cagents::daemon::current_uid())
    }

    fn from_connection(connection: UnixStream, uid: u32) -> io::Result<Self> {
        let mut credentials = std::mem::MaybeUninit::<libc::ucred>::uninit();
        let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: the owned Unix socket and correctly sized output remain live.
        if unsafe {
            libc::getsockopt(
                connection.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                credentials.as_mut_ptr().cast(),
                &mut size,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        if size as usize != std::mem::size_of::<libc::ucred>() {
            return Err(io::Error::other("incomplete manager peer credentials"));
        }
        // SAFETY: getsockopt initialized the complete ucred above.
        let credentials = unsafe { credentials.assume_init() };
        if credentials.pid <= 0 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                INVISIBLE_MANAGER,
            ));
        }
        if credentials.uid != uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                INVISIBLE_MANAGER,
            ));
        }
        let mut descriptor = -1;
        let mut size = std::mem::size_of::<i32>() as libc::socklen_t;
        // SAFETY: SO_PEERPIDFD returns a new descriptor for this exact peer.
        if unsafe {
            libc::getsockopt(
                connection.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERPIDFD,
                (&mut descriptor as *mut i32).cast(),
                &mut size,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        if descriptor < 0 {
            return Err(io::Error::other("manager peer has no pidfd"));
        }
        // SAFETY: the successful getsockopt transferred this new owned fd.
        let peer = unsafe { OwnedFd::from_raw_fd(descriptor) };
        if size as usize != std::mem::size_of::<i32>() || !peer_alive(&peer) {
            return Err(io::Error::other("manager peer is no longer live"));
        }
        let procfs = Procfs::open()?;
        let own = procfs.read("self/status")?;
        let peer_info = procfs.read(&format!("self/fdinfo/{}", peer.as_raw_fd()))?;
        if !peer_alive(&peer) {
            return Err(io::Error::other("manager peer is no longer live"));
        }
        if !same_namespace(&own, std::process::id(), &peer_info, credentials.pid) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "user manager PID namespace could not be proved",
            ));
        }
        Ok(Self {
            _connection: connection,
            peer,
            procfs,
        })
    }

    fn enroll(&self, pid: u32, scope: Scope) -> io::Result<Enrolled> {
        #[cfg(any(test, feature = "test-support"))]
        let _fixture_admission = {
            let admission = fixture_enrollment_admission(
                &manager_runtime().join("cagents-test-scope-enrollment.lock"),
                Duration::from_secs(20),
            )?;
            if !peer_alive(&self.peer) {
                return Err(io::Error::other(
                    "user manager proof failed: manager peer is no longer live",
                ));
            }
            admission
        };
        enroll_proven_process(pid, scope, || self.procfs.cgroup(pid))
    }
}

/// Fixture holders and daemons share one OS manager across their private
/// homes. Admit one enrollment at a time, including any withdrawal, and keep
/// the manager's request deadline independent of time waiting for admission.
#[cfg(any(test, feature = "test-support"))]
fn fixture_enrollment_admission(
    path: &Path,
    timeout: Duration,
) -> io::Result<cagents::instance::OwnedLock> {
    let deadline = Instant::now() + timeout;
    loop {
        match cagents::instance::owned_lock(path, libc::LOCK_EX | libc::LOCK_NB) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "waiting for fixture scope enrollment admission timed out",
                    ));
                }
                thread::sleep(POLL.min(remaining));
            }
            result => return result,
        }
    }
}

/// One procfs instance that every namespace report is read from. Only the
/// kernel's procfs reports namespaces, and entries bind-mounted over it from
/// another instance could disagree, so every entry resolves beneath this one
/// mount without crossing into another.
struct Procfs(OwnedFd);

impl Procfs {
    fn open() -> io::Result<Self> {
        Self::open_at(c"/proc")
    }

    fn open_at(path: &std::ffi::CStr) -> io::Result<Self> {
        // SAFETY: the path is NUL-terminated and outlives the call.
        let root = unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if root < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful open transferred this new owned descriptor.
        let root = unsafe { OwnedFd::from_raw_fd(root) };
        let mut statfs = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: the owned descriptor and correctly sized output remain live.
        if unsafe { libc::fstatfs(root.as_raw_fd(), statfs.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fstatfs initialized the complete statfs above.
        if unsafe { statfs.assume_init() }.f_type != libc::PROC_SUPER_MAGIC {
            return Err(io::Error::other("/proc is not procfs"));
        }
        Ok(Self(root))
    }

    fn read(&self, entry: &str) -> io::Result<String> {
        #[repr(C)]
        struct OpenHow {
            flags: u64,
            mode: u64,
            resolve: u64,
        }
        let how = OpenHow {
            flags: (libc::O_RDONLY | libc::O_CLOEXEC) as u64,
            mode: 0,
            resolve: libc::RESOLVE_BENEATH | libc::RESOLVE_NO_XDEV | libc::RESOLVE_NO_MAGICLINKS,
        };
        let entry = std::ffi::CString::new(entry).map_err(io::Error::other)?;
        // SAFETY: the root descriptor, NUL-terminated entry and open_how of the
        // stated size remain live for the call.
        let file = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                self.0.as_raw_fd(),
                entry.as_ptr(),
                &how as *const OpenHow,
                std::mem::size_of::<OpenHow>(),
            )
        };
        if file < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful openat2 transferred this new owned descriptor.
        let mut file = unsafe { fs::File::from_raw_fd(file as i32) };
        let mut contents = String::new();
        io::Read::read_to_string(&mut file, &mut contents)?;
        Ok(contents)
    }

    fn cgroup(&self, pid: u32) -> io::Result<String> {
        self.read(&format!("{pid}/cgroup"))?
            .lines()
            .find_map(|line| line.strip_prefix("0::"))
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other("unified cgroup membership unavailable"))
    }
}

/// procfs lists NSpid from its own PID namespace down to the process's. One
/// entry for ourselves proves /proc views our namespace rather than an
/// ancestor's, and then one entry for the peer, matching the PID the kernel
/// translated into our namespace, proves the peer shares it.
fn same_namespace(own: &str, own_pid: u32, peer: &str, peer_pid: i32) -> bool {
    let nspid = |status: &str| {
        let mut fields = status
            .lines()
            .filter_map(|line| line.strip_prefix("NSpid:"));
        let field = fields.next().filter(|_| fields.next().is_none());
        field.map(|pids| {
            pids.split_whitespace()
                .map(str::parse::<i64>)
                .collect::<Result<Vec<_>, _>>()
        })
    };
    matches!(nspid(own), Some(Ok(pids)) if pids == [i64::from(own_pid)])
        && matches!(nspid(peer), Some(Ok(pids)) if pids == [i64::from(peer_pid)])
}

fn peer_alive(peer: &OwnedFd) -> bool {
    loop {
        let mut descriptor = libc::pollfd {
            fd: peer.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: the owned pidfd and one initialized pollfd remain live.
        let ready = unsafe { libc::poll(&mut descriptor, 1, 0) };
        if ready >= 0 {
            return ready == 0;
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return false;
        }
    }
}

fn connect_nonblocking(path: &Path) -> io::Result<UnixStream> {
    // Never wait on a full manager socket backlog before ordinary launch.
    // SAFETY: socket returns a fresh descriptor, with atomic CLOEXEC.
    let descriptor = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if descriptor < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful socket transferred this new owned descriptor.
    let descriptor = unsafe { OwnedFd::from_raw_fd(descriptor) };
    // SAFETY: all-zero sockaddr_un is initialized before connect reads it.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let path = path.as_os_str().as_bytes();
    if path.contains(&0) || path.len() >= address.sun_path.len() {
        return Err(io::Error::other("invalid user manager socket path"));
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (to, from) in address.sun_path.iter_mut().zip(path) {
        *to = *from as libc::c_char;
    }
    let size = std::mem::offset_of!(libc::sockaddr_un, sun_path) + path.len() + 1;
    // SAFETY: size covers the initialized family/path and its terminating NUL.
    if unsafe {
        libc::connect(
            descriptor.as_raw_fd(),
            (&address as *const libc::sockaddr_un).cast(),
            size as libc::socklen_t,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(UnixStream::from(descriptor))
}

fn with_verified_manager<T>(
    proof: io::Result<ManagerNamespace>,
    request: impl FnOnce(&ManagerNamespace) -> io::Result<T>,
) -> io::Result<T> {
    let proof = proof.map_err(|error| {
        io::Error::new(error.kind(), format!("user manager proof failed: {error}"))
    })?;
    if !peer_alive(&proof.peer) {
        return Err(io::Error::other(
            "user manager proof failed: manager peer is no longer live",
        ));
    }
    // Existing trust contract: this fixed OS manager owns the well-known
    // org.freedesktop.systemd1 service on the fixed OS user bus. We do not
    // substitute a broker's credentials for the manager's, or support a
    // hostile same-UID replacement of the OS manager/service routing. Keep
    // its exact peer and namespace proof through the unchanged busctl call.
    request(&proof)
}

/// A hosted launch for which scope membership is required. Retain the proof
/// through enrollment so manager loss cannot turn a required launch into a
/// fallback between the capability check and the scope request.
pub struct HostedScope(ManagerNamespace);

impl HostedScope {
    pub fn for_launch() -> io::Result<Option<Self>> {
        if !workload::unified_hierarchy()? {
            return Ok(None);
        }
        Self::for_manager(&manager_socket())
    }

    fn for_manager(path: &Path) -> io::Result<Option<Self>> {
        match path.symlink_metadata() {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        match ManagerNamespace::connect_at(path) {
            Ok(manager) => Ok(Some(Self(manager))),
            Err(error)
                if error.kind() == io::ErrorKind::Unsupported
                    || matches!(error.raw_os_error(), Some(libc::ENOPROTOOPT | libc::ENOSYS)) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    fn enroll(self, pid: u32, scope: Scope) -> io::Result<Enrolled> {
        with_verified_manager(Ok(self.0), |manager| manager.enroll(pid, scope))
    }

    /// Enroll a holder or the trusted stage of a direct provider. Splitting
    /// the scope is for OOM isolation. It can fail as long as the process
    /// still belongs to the confirmed session scope.
    pub fn enroll_divided(self, pid: u32) -> io::Result<(String, Option<ProviderScope>)> {
        let enrolled = self.enroll(pid, Scope::DividedSession)?;
        let scope = &enrolled.membership;
        let divided = if enrolled.delegated {
            ProviderScope::divide(scope, pid)
        } else {
            ProviderScope::whole(scope).map(|whole| {
                (
                    whole,
                    Some(io::Error::other("systemd did not delegate the scope")),
                )
            })
        };
        let prepared = match divided {
            Ok((scope, unsplit)) => {
                if let Some(error) = unsplit {
                    tracing::warn!(%error, pid, "provider commands share its cgroup; a memory kill can end the provider with them");
                }
                Some(scope)
            }
            Err(error) => {
                tracing::warn!(%error, pid, "cannot prepare provider OOM isolation");
                None
            }
        };
        confirm_session_scope(pid, scope)?;
        Ok((enrolled.membership, prepared))
    }
}

pub fn enroll_hosted_holder() -> io::Result<()> {
    if let Some(scope) = HostedScope::for_launch()? {
        scope.enroll(std::process::id(), Scope::Session)?;
    }
    Ok(())
}

/// Optional isolation for the standby daemon, which launches no payload.
pub fn enroll_current_process() -> io::Result<()> {
    if !manager_available() {
        return Ok(());
    }
    enroll_daemon(std::process::id())
}

fn enroll_daemon(pid: u32) -> io::Result<()> {
    with_verified_manager(ManagerNamespace::connect(), |manager| {
        manager.enroll(pid, Scope::Daemon).map(drop)
    })
}

/// What a scope is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    /// The background service.
    Daemon,
    Session,
    /// A session whose provider and commands get leaves of their own.
    DividedSession,
}

impl Scope {
    /// Whatever is in a session's scope counts as part of that session (see
    /// [`in_session_scope`]). The service must not be in one: the updates it
    /// starts stay in its scope, and act for the person.
    fn unit(self) -> String {
        let holds = match self {
            Self::Daemon => "cagentsd",
            Self::Session | Self::DividedSession => "cagents-session",
        };
        format!("{holds}-{}.scope", uuid::Uuid::new_v4())
    }

    fn requests(self) -> &'static [&'static [&'static str]] {
        match self {
            Self::Daemon | Self::Session => WHOLE_SCOPE,
            Self::DividedSession => DIVIDED_SCOPE,
        }
    }
}

/// A confirmed scope membership, and whether systemd delegated the scope.
#[derive(Debug)]
struct Enrolled {
    membership: String,
    delegated: bool,
}

/// Enroll this holder in a divided scope before it starts its provider, so
/// the provider begins in the holder's leaf and its commands can be kept
/// apart once it runs (see [`ProviderScope::keep_commands_apart`]). The
/// existing launch stays when no user manager or division is available.
pub fn enroll_dividing_holder() -> io::Result<Option<ProviderScope>> {
    let Some(scope) = HostedScope::for_launch()? else {
        return Ok(None);
    };
    scope
        .enroll_divided(std::process::id())
        .map(|(_, scope)| scope)
}

/// What a divided scope is requested with, most capable first. systemd
/// rejects a whole transient unit request for one property it doesn't know:
/// scopes accept `OOMPolicy` from systemd 253, and older ones have no OOM
/// policy to stop them. Without delegation the scope stays one leaf.
const DIVIDED_SCOPE: &[&[&str]] = &[
    // An OOM kill in one leaf must not stop the scope, and with it the
    // provider: `continue` is systemd's default for delegated units, but the
    // provider's survival depends on it, so it is stated.
    &["Delegate", "b", "true", "OOMPolicy", "s", "continue"],
    &["Delegate", "b", "true"],
    &[],
];

/// The same for a scope that stays one leaf, such as a terminal's. systemd
/// would otherwise stop all of it, the shell and the agent in it included,
/// once the kernel ends any one command there for want of memory.
const WHOLE_SCOPE: &[&[&str]] = &[&["OOMPolicy", "s", "continue"], &[]];

/// Delegation lets the provider's owner divide the scope; systemd leaves the
/// cgroups below a delegated unit to it. A divided scope is asked for in
/// forms older systemd accepts too, down to the undelegated scope.
fn enroll_proven_process(
    pid: u32,
    scope: Scope,
    membership: impl Fn() -> io::Result<String>,
) -> io::Result<Enrolled> {
    first_accepted(scope.requests(), |properties| {
        let unit = scope.unit();
        #[cfg(test)]
        tests::requested(&unit);
        match enroll_with(
            scope_request(&unit, pid, properties),
            &unit,
            TIMEOUT,
            &membership,
        ) {
            // systemd may still run a request given up on, once the process
            // has exited or is exiting: the scope it starts holds nothing and
            // is never stopped. Settle it before the process goes on.
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                let mut observation = manager::WithdrawalObservation::default();
                match manager::withdraw(&unit, &membership, &mut observation) {
                    Ok(Some(membership)) => Ok(membership),
                    Ok(None) if !ENROLLMENT_TEST_EVIDENCE => Err(error),
                    Err(withdrawal) if !ENROLLMENT_TEST_EVIDENCE => Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("{error}; withdrawing the request failed: {withdrawal}"),
                    )),
                    outcome => {
                        let mut reason = format!("{error}. Target PID {pid}. {observation}");
                        if let Err(withdrawal) = outcome {
                            use std::fmt::Write as _;
                            let _ = write!(reason, " Withdrawing the request failed: {withdrawal}");
                        }
                        Err(io::Error::new(io::ErrorKind::TimedOut, reason))
                    }
                }
            }
            result => result,
        }
    })
}

/// How long a session scope must have run before an empty one is collected.
/// A scope starts with its processes, so a minute leaves wide room for
/// anything about systemd's start this code doesn't foresee.
const COLLECTABLE_AFTER: Duration = Duration::from_secs(60);

/// Stop the running session scopes that hold no process: those an enrollment
/// couldn't withdraw, under a user manager too slow to answer in time, and
/// those earlier versions left. Returns how many were stopped; a scope with a
/// process, a queued job or a recent start is left alone.
pub fn collect_empty_scopes() -> io::Result<usize> {
    collect_empty_scopes_after(COLLECTABLE_AFTER)
}

fn collect_empty_scopes_after(age: Duration) -> io::Result<usize> {
    if !manager_available() {
        return Ok(0);
    }
    with_verified_manager(ManagerNamespace::connect(), |_| {
        manager::collect_empty_scopes(age)
    })
}

/// The membership from the first request systemd accepts. Only a refused
/// request is retried: one that timed out may still be queued, and could
/// yet move the process into its unit.
fn first_accepted(
    requests: &[&'static [&'static str]],
    mut enroll: impl FnMut(&'static [&'static str]) -> io::Result<String>,
) -> io::Result<Enrolled> {
    let mut refused = io::Error::other("no scope request");
    for properties in requests {
        match enroll(properties) {
            Ok(membership) => {
                return Ok(Enrolled {
                    membership,
                    delegated: properties.contains(&"Delegate"),
                });
            }
            Err(error) if error.get_ref().is_some_and(|inner| inner.is::<Refused>()) => {
                refused = error;
            }
            Err(error) => return Err(error),
        }
    }
    Err(refused)
}

fn scope_request(unit: &str, pid: u32, properties: &[&str]) -> Command {
    let mut command = Command::new("busctl");
    if ENROLLMENT_TEST_EVIDENCE {
        command.arg("--json=short").stdout(Stdio::piped());
    } else {
        command.stdout(Stdio::null());
    }
    command
        .env("XDG_RUNTIME_DIR", manager_runtime())
        .env_remove("DBUS_SESSION_BUS_ADDRESS");
    let count = (3 + properties.len() / 3).to_string();
    let pid = pid.to_string();
    command
        .args([
            "--user",
            // enroll_with's deadline bounds the request. busctl's own must not
            // end it first: a request systemd may still run would read as
            // refused, and be followed by a second one.
            "--timeout=60s",
            "call",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "StartTransientUnit",
            "ssa(sv)a(sa(sv))",
            unit,
            "fail",
            &count,
            "PIDs",
            "au",
            "1",
            &pid,
            "Slice",
            "s",
            "app.slice",
            "CollectMode",
            "s",
            "inactive-or-failed",
        ])
        .args(properties)
        .arg("0")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: only the existing close_range syscall runs after fork. In
    // particular busctl never receives the holder's IPC or cwd capabilities.
    unsafe {
        command.pre_exec(cagents::daemon::seal_inherited_descriptors);
    }
    command
}

/// systemd answered a scope request with an error.
#[derive(Debug)]
struct Refused(std::process::ExitStatus);

impl std::fmt::Display for Refused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "user scope request failed: {}", self.0)
    }
}

impl std::error::Error for Refused {}

/// Wait for the owned helper's exit notification, keeping the caller's
/// deadline. Fall back to checking the child if its pidfd cannot be observed.
fn wait_for_scope_call(child: &mut Child, deadline: Instant) -> io::Result<Option<ExitStatus>> {
    if let Ok(pin) = cagents::pinned_process::PinnedChild::of(child)
        && let Ok(true) = pin
            .process()
            .wait_for_exit(deadline.saturating_duration_since(Instant::now()))
    {
        return child.wait().map(Some);
    }
    loop {
        let status = child.try_wait()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if status.is_some() || remaining.is_zero() {
            return Ok(status);
        }
        thread::sleep(POLL.min(remaining));
    }
}

fn enroll_with(
    mut command: Command,
    unit: &str,
    timeout: Duration,
    membership: impl FnMut() -> io::Result<String>,
) -> io::Result<String> {
    let started = Instant::now();
    let deadline = started + timeout;
    // Held until this function's final wait. A retained actor's orphan sweep
    // must not consume the status this scope request is waiting for.
    let (mut child, _registration) = crate::adopted_orphans::spawn_owned(&mut command)?;
    match wait_for_scope_call(&mut child, deadline)? {
        Some(status) if status.success() => {}
        Some(status) => return Err(io::Error::other(Refused(status))),
        None => {
            let _ = child.kill();
            let _ = child.wait();
            let reason = "user scope request timed out";
            let reason = if ENROLLMENT_TEST_EVIDENCE {
                format!("{reason} for {unit}")
            } else {
                reason.into()
            };
            return Err(io::Error::new(io::ErrorKind::TimedOut, reason));
        }
    }
    confirm_scope_membership(unit, started, deadline, membership, || {
        child.stdout.take().and_then(scope_start_job)
    })
}

/// StartTransientUnit acknowledges a queued job. Require kernel proof of
/// membership in the exact unit before the provider can start.
fn confirm_scope_membership(
    unit: &str,
    started: Instant,
    deadline: Instant,
    mut membership: impl FnMut() -> io::Result<String>,
    start_job: impl FnOnce() -> Option<u64>,
) -> io::Result<String> {
    // Check more closely just after the reply, when membership usually moves.
    let acknowledged = Instant::now();
    let early_until = acknowledged + EARLY_MEMBERSHIP_WINDOW;
    loop {
        let current = membership()?;
        if current.rsplit('/').next() == Some(unit) {
            return Ok(current);
        }
        let now = Instant::now();
        let remaining = deadline.saturating_duration_since(now);
        if remaining.is_zero() {
            let reason = "user scope membership was not confirmed";
            if !ENROLLMENT_TEST_EVIDENCE {
                return Err(io::Error::new(io::ErrorKind::TimedOut, reason));
            }
            let job = start_job().map_or_else(|| "unknown".into(), |job| job.to_string());
            let elapsed_ms = acknowledged.duration_since(started).as_millis();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "{reason} for {unit}. \
                     Systemd acknowledged start job {job} after {elapsed_ms} ms. \
                     Kernel cgroup was {current:?}"
                ),
            ));
        }
        let interval = if now < early_until {
            EARLY_MEMBERSHIP_POLL
        } else {
            POLL
        };
        thread::sleep(interval.min(remaining));
    }
}

fn scope_start_job(mut stdout: impl AsFd + Read) -> Option<u64> {
    // The helper has exited and its single reply fits in one bounded read.
    // A concurrent fork can still retain the write end until it execs.
    cagents::descriptor::set_nonblocking(stdout.as_fd()).ok()?;
    let mut reply = [0; 512];
    let length = stdout.read(&mut reply).ok()?;
    parse_scope_start_job(&reply[..length])
}

fn parse_scope_start_job(reply: &[u8]) -> Option<u64> {
    let reply: serde_json::Value = serde_json::from_slice(reply).ok()?;
    reply["data"][0]
        .as_str()?
        .strip_prefix("/org/freedesktop/systemd1/job/")?
        .parse()
        .ok()
}

/// The session scope a membership path belongs to: the scope itself, or a
/// leaf a provider scope was divided into.
fn session_scope(membership: &str) -> Option<&str> {
    let (parent, leaf) = membership.rsplit_once('/')?;
    let scope = if leaf == "provider" || leaf.starts_with("command-") {
        parent
    } else {
        membership
    };
    scope
        .rsplit('/')
        .next()
        .is_some_and(manager::is_session_scope)
        .then_some(scope)
}

pub fn in_session_scope(pid: u32) -> io::Result<bool> {
    Ok(fs::read_to_string(format!("/proc/{pid}/cgroup"))?
        .lines()
        .filter_map(|line| line.strip_prefix("0::"))
        .any(|membership| session_scope(membership).is_some()))
}

pub fn confirm_session_scope(pid: u32, expected: &str) -> io::Result<()> {
    let membership = cgroup(pid).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("cannot read required user scope membership: {error}"),
        )
    })?;
    if session_scope(&membership) != Some(expected) {
        return Err(io::Error::other(
            "required user scope membership was not confirmed",
        ));
    }
    Ok(())
}

/// Holder constructors have no tracing subscriber. Their daemon checks the
/// holder and payload after startup. A retained actor can own a direct
/// provider in a separate session scope.
pub fn warn_if_shared(holder: u32, root: u32) {
    if !manager_available() {
        return;
    }
    let isolated = (|| {
        let caller = cgroup(std::process::id())?;
        let owner = cgroup(holder)?;
        let provider = cgroup(root)?;
        let caller = session_scope(&caller);
        let separate =
            |membership: &str| session_scope(membership).is_some_and(|scope| Some(scope) != caller);
        Ok::<_, io::Error>(separate(&owner) && separate(&provider))
    })();
    if !matches!(isolated, Ok(true)) {
        tracing::warn!(
            holder,
            root,
            "holder scope isolation unavailable; provider uses existing launch fallback"
        );
    }
}

/// Scope outcomes for tests of the owners that enroll their processes.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support {
    use super::*;

    pub fn rejected_scope_request() -> io::Result<()> {
        enroll_with(
            Command::new("false"),
            "fixture.scope",
            Duration::from_secs(1),
            || panic!("failed request must not verify membership"),
        )
        .map(drop)
    }

    pub fn assert_separate(holder: u32, root: u32) {
        if HostedScope::for_launch().unwrap().is_none() {
            eprintln!("scope isolation unqualified: no provable Linux user scope");
            return;
        }
        let owner = cgroup(holder).unwrap();
        assert_ne!(owner, cgroup(std::process::id()).unwrap());
        assert_eq!(owner, cgroup(root).unwrap());
        assert!(session_scope(&owner).is_some(), "{owner}");
    }

    /// Each process `root` started has left its divided provider leaf for a
    /// command leaf of the same scope.
    pub fn assert_commands_apart(root: u32) {
        let provider = cgroup(root).unwrap();
        let Some(scope) = provider.strip_suffix("/provider") else {
            eprintln!("command cgroups unqualified: provider scope undivided ({provider})");
            return;
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let children = loop {
            let children = std::fs::read_to_string(format!("/proc/{root}/task/{root}/children"))
                .unwrap()
                .split_whitespace()
                .map(|pid| pid.parse::<u32>().unwrap())
                .collect::<Vec<_>>();
            if !children.is_empty() {
                break children;
            }
            assert!(Instant::now() < deadline, "the provider started no command");
            std::thread::sleep(Duration::from_millis(20));
        };
        for child in children {
            loop {
                let leaf = cgroup(child).unwrap();
                if leaf
                    .strip_prefix(scope)
                    .and_then(|name| name.strip_prefix("/command-"))
                    .is_some()
                {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "command {child} stayed in {leaf}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        static REQUESTED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// Each scope this thread requests, for tests that check what became of it.
    pub(super) fn requested(unit: &str) {
        REQUESTED.with(|requested| requested.borrow_mut().push(unit.to_owned()));
    }

    #[test]
    fn fixture_scope_requests_have_exclusive_admission() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("enrollment.lock");
        let admission = fixture_enrollment_admission(&path, Duration::ZERO).unwrap();
        assert_eq!(
            fixture_enrollment_admission(&path, Duration::ZERO)
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        drop(admission);
        assert!(fixture_enrollment_admission(&path, Duration::ZERO).is_ok());
    }

    /// Many requests at once, for processes that exit while theirs may still
    /// be queued: the conditions that left thousands of empty scopes. A
    /// manager this loaded can outlast a withdrawal, so the collection that
    /// backs it up runs too. Run by hand; it loads the user manager.
    #[test]
    #[ignore = "loads the OS user manager"]
    fn concurrent_requests_for_exiting_processes_leave_no_scope_running() {
        if !manager_available() {
            eprintln!("scope withdrawal unqualified: OS user manager unavailable");
            return;
        }
        let workers: Vec<_> = (0..200)
            .map(|index| {
                thread::spawn(move || {
                    let mut child = Command::new("/bin/sleep")
                        .arg(format!("0.0{}", index % 9 + 1))
                        .spawn()
                        .unwrap();
                    let enrolled = with_verified_manager(ManagerNamespace::connect(), |manager| {
                        enroll_proven_process(child.id(), Scope::Session, || {
                            manager.procfs.cgroup(child.id())
                        })
                        .map(drop)
                    });
                    // Reaped late, as a busy parent would.
                    thread::sleep(Duration::from_secs(3));
                    child.wait().unwrap();
                    (
                        enrolled.is_ok(),
                        REQUESTED.with(|requested| requested.take()),
                    )
                })
            })
            .collect();
        let mut enrolled = 0;
        let mut units = Vec::new();
        for worker in workers {
            let (ok, requested) = worker.join().unwrap();
            enrolled += usize::from(ok);
            units.extend(requested);
        }
        // Give systemd time to stop scopes whose processes exited.
        thread::sleep(Duration::from_secs(5));
        let collected = collect_empty_scopes_after(Duration::ZERO).unwrap();
        let state = Command::new("systemctl")
            .args(["--user", "show", "--property=ActiveState", "--value"])
            .args(&units)
            .output()
            .unwrap();
        let running = String::from_utf8_lossy(&state.stdout)
            .lines()
            .filter(|state| *state == "active")
            .count();
        eprintln!(
            "{} requests, {enrolled} enrolled, {collected} collected, {running} left running",
            units.len()
        );
        assert_eq!(running, 0);
    }

    /// A process that has exited but isn't reaped gets a scope systemd
    /// starts empty and never stops (#2414). Enrollment must not leave it.
    #[test]
    fn a_scope_requested_for_an_exiting_process_is_not_left_running() {
        if !manager_available() {
            eprintln!("scope withdrawal unqualified: OS user manager unavailable");
            return;
        }
        let mut child = Command::new("true").spawn().unwrap();
        let pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !fs::read_to_string(format!("/proc/{pid}/stat"))
            .unwrap()
            .rsplit_once(") ")
            .unwrap()
            .1
            .starts_with('Z')
        {
            assert!(Instant::now() < deadline, "the child never exited");
            thread::sleep(POLL);
        }
        REQUESTED.with(|requested| requested.borrow_mut().clear());
        for scope in [Scope::Daemon, Scope::Session, Scope::DividedSession] {
            let enrolled = with_verified_manager(ManagerNamespace::connect(), |manager| {
                enroll_proven_process(pid, scope, || manager.procfs.cgroup(pid)).map(drop)
            });
            assert!(enrolled.is_err(), "an exited process was enrolled");
        }
        child.wait().unwrap();
        let units = REQUESTED.with(|requested| requested.take());
        assert!(!units.is_empty());
        for unit in units {
            let state = Command::new("systemctl")
                .args(["--user", "show", "--property=ActiveState", "--value", &unit])
                .output()
                .unwrap();
            assert_ne!(
                String::from_utf8_lossy(&state.stdout).trim(),
                "active",
                "{unit} was left running"
            );
        }
    }

    /// What the service starts, such as an update, is in its scope too, and
    /// must not count as something a chat or terminal runs.
    #[test]
    fn what_the_service_starts_is_not_part_of_a_session() {
        assert!(manager::is_session_scope(&Scope::Session.unit()));
        assert!(manager::is_session_scope(&Scope::DividedSession.unit()));
        assert!(!manager::is_session_scope(&Scope::Daemon.unit()));
        if !manager_available() {
            eprintln!("service scope unqualified: OS user manager unavailable");
            return;
        }
        let mut service = Command::new("sleep").arg("60").spawn().unwrap();
        let pid = service.id();
        let enrolled = enroll_daemon(pid).and_then(|()| cgroup(pid));
        let session = in_session_scope(pid);
        service.kill().unwrap();
        service.wait().unwrap();
        let scope = enrolled.unwrap();
        assert!(
            scope.rsplit('/').next().unwrap().starts_with("cagentsd-"),
            "{scope}"
        );
        assert!(!session.unwrap(), "{scope}");
    }

    #[test]
    fn unproved_manager_never_attempts_numeric_pid_enrollment() {
        for error in [libc::ENOPROTOOPT, libc::EPERM, libc::EACCES, libc::ENOENT] {
            let refused =
                with_verified_manager::<()>(Err(io::Error::from_raw_os_error(error)), |_| {
                    panic!("unproved manager must not receive a scope request")
                })
                .unwrap_err();
            assert!(
                refused
                    .to_string()
                    .starts_with("user manager proof failed: ")
            );
        }
    }

    #[test]
    fn a_manager_that_exited_after_its_proof_receives_no_request() {
        let mut child = Command::new("true").spawn().unwrap();
        // SAFETY: pidfd_open returns a new descriptor for this unreaped child.
        let peer = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id(), 0) };
        assert!(peer >= 0);
        // SAFETY: the successful syscall transferred this new owned descriptor.
        let peer = unsafe { OwnedFd::from_raw_fd(peer as i32) };
        child.wait().unwrap();
        let proof = ManagerNamespace {
            _connection: UnixStream::pair().unwrap().0,
            peer,
            procfs: Procfs::open().unwrap(),
        };
        let refused = with_verified_manager::<()>(Ok(proof), |_| panic!("dead manager request"));
        assert_eq!(
            refused.unwrap_err().to_string(),
            "user manager proof failed: manager peer is no longer live"
        );
    }

    #[test]
    fn a_directory_outside_procfs_cannot_supply_namespace_reports() {
        let directory = tempfile::tempdir().unwrap();
        let path = std::ffi::CString::new(directory.path().as_os_str().as_bytes()).unwrap();
        assert_eq!(
            Procfs::open_at(&path).err().unwrap().to_string(),
            "/proc is not procfs"
        );
    }

    /// Binds a forged report over a real entry, in a mount namespace of a child
    /// test process where unprivileged namespaces allow.
    #[test]
    fn a_report_bind_mounted_over_procfs_is_refused() {
        const CHILD: &str = "CAGENTS_SCOPE_PROCFS_MOUNT_TEST";
        let unshare = || {
            let mut command = Command::new("unshare");
            command.args(["--user", "--map-root-user", "--mount"]);
            command
        };
        if std::env::var_os(CHILD).is_none() {
            if !unshare()
                .arg("true")
                .status()
                .is_ok_and(|status| status.success())
            {
                eprintln!("skipped: no unprivileged mount namespace");
                return;
            }
            let name = module_path!().split_once("::").unwrap().1;
            let output = unshare()
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    &format!("{name}::a_report_bind_mounted_over_procfs_is_refused"),
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "the namespaced fixture failed: {stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let forged = directory.path().join("status");
        fs::write(&forged, "NSpid:\t1\n").unwrap();
        let entry = format!("{}/status", std::process::id());
        let status = Command::new("mount")
            .arg("--bind")
            .arg(&forged)
            .arg(format!("/proc/{entry}"))
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(
            Procfs::open()
                .unwrap()
                .read(&entry)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EXDEV)
        );
    }

    #[test]
    fn namespace_proof_requires_one_shared_namespace_view() {
        let own = "Name:\tcagentsd\nNSpid:\t40\n";
        let peer = "pos:\t0\nPid:\t7\nNSpid:\t7\n";
        let cases = [
            (own, 40, peer, 7, true),
            // /proc belongs to an ancestor namespace.
            ("NSpid:\t900\t40\n", 40, peer, 7, false),
            // The peer lives in a descendant namespace.
            (own, 40, "NSpid:\t7\t1\n", 7, false),
            (own, 40, "NSpid:\t8\n", 7, false),
            // An exited peer, or a kernel without NSpid in pidfd fdinfo.
            (own, 40, "Pid:\t-1\nNSpid:\t-1\n", 7, false),
            (own, 40, "pos:\t0\nPid:\t7\n", 7, false),
            (own, 41, peer, 7, false),
            ("Name:\tcagentsd\n", 40, peer, 7, false),
            ("NSpid:\t40\nNSpid:\t40\n", 40, peer, 7, false),
        ];
        for (own, own_pid, peer, peer_pid, proved) in cases {
            assert_eq!(
                same_namespace(own, own_pid, peer, peer_pid),
                proved,
                "{own:?} {peer:?}"
            );
        }
    }

    #[test]
    fn namespace_reports_resolve_only_within_one_procfs_mount() {
        let procfs = Procfs::open().unwrap();
        assert!(procfs.read("self/status").unwrap().contains("NSpid:"));
        assert_eq!(
            procfs.read("../etc/hostname").unwrap_err().raw_os_error(),
            Some(libc::EXDEV)
        );
        // A magic link leads out of this mount just as a bind mount would.
        assert_eq!(
            procfs
                .read("self/cwd/Cargo.toml")
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ELOOP)
        );
    }

    #[test]
    fn the_os_user_manager_is_proved_without_ptrace_access() {
        if !manager_available() {
            eprintln!("no OS user manager; scope isolation unqualified here");
            return;
        }
        let own = Procfs::open().unwrap().read("self/status").unwrap();
        if !own.lines().any(|line| {
            line.strip_prefix("NSpid:")
                .is_some_and(|pids| pids.split_whitespace().count() == 1)
        }) {
            eprintln!("/proc views an ancestor PID namespace; scope isolation unqualified here");
            return;
        }
        match ManagerNamespace::connect() {
            Ok(_) => {}
            // A container sharing /run/user cannot see the host's manager.
            Err(error) if error.to_string() == INVISIBLE_MANAGER => {
                eprintln!("OS user manager is outside our PID namespace; unqualified here");
            }
            Err(error) => panic!("OS user manager proof failed: {error}"),
        }
    }

    #[test]
    fn kernel_peer_identity_refuses_an_unowned_connection_before_requesting() {
        let (connection, _peer) = UnixStream::pair().unwrap();
        let wrong_uid = cagents::daemon::current_uid().wrapping_add(1);
        let proof = ManagerNamespace::from_connection(connection, wrong_uid);
        assert!(proof.is_err());
        with_verified_manager::<()>(proof, |_| panic!("wrong peer must not receive a request"))
            .unwrap_err();
    }

    #[test]
    fn real_same_namespace_peer_is_proved_or_optional_kernel_support_fails_closed() {
        let (connection, _peer) = UnixStream::pair().unwrap();
        let proof = ManagerNamespace::from_connection(connection, cagents::daemon::current_uid());
        match proof {
            Ok(proof) => {
                let peer = proof.peer.as_raw_fd();
                let connection = proof._connection.as_raw_fd();
                let mut requested = false;
                let error = with_verified_manager::<()>(Ok(proof), |_| {
                    for descriptor in [peer, connection] {
                        // SAFETY: the proof must retain all owned descriptors
                        // until the request returns; F_GETFD has no side effect.
                        let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
                        assert_ne!(flags, -1);
                        assert_ne!(flags & libc::FD_CLOEXEC, 0);
                    }
                    requested = true;
                    Err(io::Error::other("fixture verified request refused"))
                })
                .unwrap_err();
                assert!(requested);
                assert_eq!(error.to_string(), "fixture verified request refused");
                eprintln!("actual kernel peer pidfd/PID-namespace proof succeeded");
            }
            Err(error) => {
                // Older kernels and confinement can deny these optional APIs.
                // Verify real refusal, not a fictional positive manager proof.
                assert!(matches!(error.raw_os_error(), Some(libc::ENOPROTOOPT)));
                eprintln!("kernel manager proof unavailable; no scope request: {error}");
                with_verified_manager::<()>(Err(error), |_| panic!("unproved peer request"))
                    .unwrap_err();
            }
        }
    }

    #[test]
    fn private_peer_connection_is_nonblocking_without_a_manager_request() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fixture.sock");
        let listener = cagents::descriptor::bind(&path).unwrap();
        let connection = connect_nonblocking(&path).unwrap();
        let (_accepted, _) = cagents::descriptor::accept(&listener).unwrap();
        // SAFETY: F_GETFL only observes the owned socket's status flags.
        let flags = unsafe { libc::fcntl(connection.as_raw_fd(), libc::F_GETFL) };
        assert_ne!(flags, -1);
        assert_ne!(flags & libc::O_NONBLOCK, 0);
        assert!(connect_nonblocking(&directory.path().join("absent")).is_err());
    }

    #[test]
    fn absent_manager_allows_launch_but_a_stale_manager_socket_fails() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("manager.sock");
        assert!(HostedScope::for_manager(&path).unwrap().is_none());
        let listener = cagents::descriptor::bind(&path).unwrap();
        // Leave the socket inode behind but disable listening even if a
        // concurrent fork still holds a copy of the close-on-exec descriptor.
        // SAFETY: the listener owns this live socket throughout shutdown.
        assert_eq!(
            unsafe { libc::shutdown(listener.as_raw_fd(), libc::SHUT_RDWR) },
            0
        );
        let Err(error) = HostedScope::for_manager(&path) else {
            panic!("an unreachable manager must not allow an unscoped launch");
        };
        assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
    }

    #[test]
    fn older_systemd_still_gets_a_scope_and_a_queued_request_is_not_repeated() {
        // Each request's properties, and whether this fixture systemd knows
        // them all: it predates scope `OOMPolicy`.
        let mut asked = Vec::new();
        let enrolled = first_accepted(DIVIDED_SCOPE, |properties| {
            asked.push(properties.to_vec());
            let command = if properties.contains(&"OOMPolicy") {
                "/bin/false"
            } else {
                "/bin/true"
            };
            enroll_with(
                Command::new(command),
                "fixture.scope",
                Duration::from_secs(1),
                || Ok("/app.slice/fixture.scope".into()),
            )
        })
        .unwrap();
        assert_eq!(asked, [DIVIDED_SCOPE[0], DIVIDED_SCOPE[1]]);
        assert!(enrolled.delegated);
        assert_eq!(enrolled.membership, "/app.slice/fixture.scope");

        // One that isn't divided is asked for without the policy as well.
        let mut asked = Vec::new();
        let enrolled = first_accepted(WHOLE_SCOPE, |properties| {
            asked.push(properties.to_vec());
            enroll_with(
                Command::new(if properties.is_empty() {
                    "/bin/true"
                } else {
                    "/bin/false"
                }),
                "fixture.scope",
                Duration::from_secs(1),
                || Ok("/app.slice/fixture.scope".into()),
            )
        })
        .unwrap();
        assert_eq!(asked, WHOLE_SCOPE);
        assert!(!enrolled.delegated);

        // Refused throughout: the scope stays whole, as without division.
        let enrolled = first_accepted(DIVIDED_SCOPE, |properties| {
            enroll_with(
                Command::new(if properties.is_empty() {
                    "/bin/true"
                } else {
                    "/bin/false"
                }),
                "fixture.scope",
                Duration::from_secs(1),
                || Ok("/app.slice/fixture.scope".into()),
            )
        })
        .unwrap();
        assert!(!enrolled.delegated);

        let mut attempts = 0;
        let error = first_accepted(DIVIDED_SCOPE, |_| {
            attempts += 1;
            let mut command = Command::new("/bin/sleep");
            command.arg("30");
            enroll_with(
                command,
                "fixture.scope",
                Duration::from_millis(30),
                || unreachable!(),
            )
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(attempts, 1);
    }

    #[test]
    fn rejected_scope_request_provides_no_membership() {
        let error = super::test_support::rejected_scope_request().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
    }
    #[test]
    fn diagnostic_job_reply_does_not_wait_for_a_retained_pipe_writer() {
        use std::io::Write;

        let job = br#"{"type":"o","data":["/org/freedesktop/systemd1/job/37"]}"#;
        for (reply, expected) in [(job.as_slice(), Some(37)), (b"".as_slice(), None)] {
            let (reader, mut writer) = std::io::pipe().unwrap();
            writer.write_all(reply).unwrap();
            let (done, observed) = std::sync::mpsc::channel();
            let run = thread::spawn(move || done.send(scope_start_job(reader)).unwrap());
            let result = observed.recv_timeout(Duration::from_secs(2));
            drop(writer);
            run.join().unwrap();
            assert_eq!(result.unwrap(), expected);
        }
    }

    #[test]
    fn successful_request_requires_exact_confirmed_membership() {
        let job_reply = br#"{"type":"o","data":["/org/freedesktop/systemd1/job/37"]}"#;
        let now = Instant::now();
        let error = confirm_scope_membership(
            "fixture.scope",
            now,
            now,
            || Ok("/app.slice/other.scope".into()),
            || parse_scope_start_job(job_reply),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        let detail = error.to_string();
        assert!(detail.contains("membership was not confirmed for fixture.scope"));
        assert!(detail.contains("acknowledged start job 37 after"));
        assert!(detail.contains("Kernel cgroup was \"/app.slice/other.scope\""));
        confirm_scope_membership(
            "fixture.scope",
            now,
            now,
            || Ok("/app.slice/fixture.scope".into()),
            || panic!("collect the job reply only on failure"),
        )
        .unwrap();
    }
    #[test]
    fn hung_scope_request_is_bounded_and_reaped() {
        let mut command = Command::new("/bin/sleep");
        command.arg("30");
        let started = Instant::now();
        assert_eq!(
            enroll_with(
                command,
                "fixture.scope",
                Duration::from_millis(30),
                || unreachable!()
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::TimedOut
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn scope_call_wait_reaps_the_owned_helper_and_returns_its_status() {
        let (mut child, _registration) =
            crate::adopted_orphans::spawn_owned(Command::new("/bin/sh").args(["-c", "exit 23"]))
                .unwrap();
        let pid = child.id();
        let status = wait_for_scope_call(&mut child, Instant::now() + Duration::from_secs(2))
            .unwrap()
            .expect("scope helper exited before the deadline");
        assert_eq!(status.code(), Some(23));
        assert!(cagents::pinned_process::PinnedChild::of_pid(pid).is_err());
    }

    #[test]
    fn a_divided_provider_scope_is_still_its_session_scope() {
        let scope = "/user.slice/app.slice/cagents-session-a.scope";
        for membership in [
            scope.to_owned(),
            format!("{scope}/provider"),
            format!("{scope}/command-3"),
        ] {
            assert_eq!(session_scope(&membership), Some(scope), "{membership}");
        }
        for foreign in [
            "/user.slice/app.slice/other.scope",
            "/user.slice/app.slice/other.scope/provider",
            "/user.slice/app.slice/cagents-session-a.scope/elsewhere",
        ] {
            assert_eq!(session_scope(foreign), None, "{foreign}");
        }
    }
}
